import 'dart:async';
import 'dart:io';

import 'package:desktop_webview_window/desktop_webview_window.dart';
import 'package:flutter/services.dart'
    show MethodChannel, MissingPluginException, PlatformException;
import 'package:flutter_secure_storage/flutter_secure_storage.dart';

import 'vk_oauth.dart';

/// Вход в VK через OAuth-окно WebView.
///
/// Токен нужен для подключения к VK-звонкам: с декабря 2026 VK отключил
/// анонимный вход в звонки. На Windows/Linux/macOS окно входа — WebView2
/// (`desktop_webview_window`), на iOS — нативный WKWebView через канал
/// `ru.volna/vk_auth`. Токен хранится в защищённом хранилище ОС (Keychain на
/// iOS, DPAPI на Windows), а если оно недоступно на десктопе — в файле
/// `%APPDATA%\Volna\vk_token`.
class VkAuth {
  VkAuth._();

  static const FlutterSecureStorage _storage = FlutterSecureStorage();
  static const String _key = 'vk_eternal_token';
  static const MethodChannel _iosChannel = MethodChannel('ru.volna/vk_auth');

  static const String _authUrl =
      'https://oauth.vk.ru/authorize?'
      'client_id=7793118&'
      'scope=1073737727&'
      'redirect_uri=https://oauth.vk.ru/blank.html&'
      'display=page&'
      'response_type=token&'
      'revoke=1&'
      'v=5.199';

  static const Duration _loginTimeout = Duration(minutes: 5);
  static const Duration _warmupDelay = Duration(seconds: 2);
  static const int _maxSilentRestarts = 1;
  static const String _warmupUrl = 'https://vk.com/';
  static const String _authLabel = 'oauth.vk.ru/authorize';

  /// Подсказка после входа (например, о резервном файле токена).
  static String? lastNotice;

  /// Резервный файл токена есть только на десктопе; на iOS токен хранится
  /// исключительно в связке ключей.
  static File? get _fallbackFile {
    if (Platform.isIOS) return null;
    final base =
        Platform.environment['APPDATA'] ?? Directory.systemTemp.path;
    return File(
      '$base${Platform.pathSeparator}Volna${Platform.pathSeparator}vk_token',
    );
  }

  /// Открывает окно VK. Возвращает `null` при успехе или текст ошибки.
  static Future<String?> login() async {
    if (Platform.isIOS) return _loginIos();
    if (Platform.isAndroid) {
      return 'Вход в VK на Android пока недоступен. '
          'Выберите режим «Без входа в VK».';
    }

    final available = await WebviewWindow.isWebviewAvailable();
    if (!available) {
      return 'Не удалось открыть окно входа VK: компонент WebView2 недоступен. '
          'Установите Microsoft Edge WebView2 Runtime и повторите попытку.';
    }

    final completer = Completer<String?>();

    late final Webview webview;
    try {
      webview = await WebviewWindow.create(
        configuration: CreateConfiguration(
          title: 'Вход в VK — Волна',
          titleBarHeight: 0,
          windowWidth: 500,
          windowHeight: 700,
          userDataFolderWindows: webviewDataDir('vk_auth_data'),
        ),
      );
    } catch (error) {
      return 'Не удалось открыть окно входа VK: $error';
    }

    var finished = false;
    var busy = false;
    var silentRestarts = 0;
    String? lastHref;
    Timer? poll;
    Timer? deadline;

    void finish(String? error) {
      if (finished) return;
      finished = true;
      poll?.cancel();
      deadline?.cancel();
      if (!completer.isCompleted) completer.complete(error);
      try {
        webview.removeAllWebMessageReceivedCallback();
      } catch (_) {}
      _closeQuietly(webview);
    }

    Future<void> retryAfterSilent() async {
      if (silentRestarts >= _maxSilentRestarts) {
        finish('VK не выдал токен за два прохода входа. Попробуйте ещё раз.');
        return;
      }
      silentRestarts++;
      // Прогреваем vk.com, чтобы VK показал кнопку «Продолжить как …»
      // и на втором проходе вернул access_token.
      try {
        await webview.launch(_warmupUrl);
      } catch (_) {}
      await Future<void>.delayed(_warmupDelay);
      try {
        await webview.launch(_authUrl);
      } catch (_) {}
      await Future<void>.delayed(const Duration(milliseconds: 800));
    }

    webview.onClose.then((_) {
      finish('Окно входа VK закрыто до завершения авторизации.');
    });

    poll = Timer.periodic(const Duration(milliseconds: 500), (timer) async {
      if (finished || busy) return;

      String? href;
      try {
        href = await webview.evaluateJavaScript('window.location.href');
      } catch (_) {
        return;
      }
      if (href == null || href.isEmpty) return;

      final url = unwrapEvaluatedUrl(href);
      if (url != lastHref) lastHref = url;

      final capture = parseVkAuthUrl(href);
      if (capture == null) return;
      if (!capture.hasToken &&
          !capture.hasError &&
          !capture.hasCode &&
          !capture.silentToken) {
        return;
      }

      busy = true;
      try {
        if (capture.hasToken) {
          finish(await save(capture.accessToken!));
        } else if (capture.hasError) {
          final description = capture.errorDescription ?? '';
          finish(
            'VK отклонил вход (${capture.error}): $description'.trim(),
          );
        } else if (capture.hasCode) {
          finish('VK вернул код подтверждения вместо токена. Повторите вход.');
        } else {
          await retryAfterSilent();
        }
      } finally {
        if (!finished) busy = false;
      }
    });

    deadline = Timer(_loginTimeout, () {
      if (finished) return;
      finish(
        'Время ожидания входа в VK истекло (${_loginTimeout.inMinutes} мин). '
        'Попробуйте снова.',
      );
    });

    try {
      await webview.launch(_authUrl);
    } catch (_) {
      finish('Не удалось открыть страницу входа $_authLabel.');
    }
    return completer.future;
  }

  static void _closeQuietly(Webview webview) {
    try {
      webview.close();
    } catch (_) {}
  }

  /// Вход через нативный WKWebView (iOS). Нативная часть возвращает URL
  /// колбэка VK (`blank.html#access_token=…` / `#error=…`), а разбор и
  /// сохранение токена остаются общими с десктопом.
  static Future<String?> _loginIos() async {
    const timeoutMarker = 'volna:timeout';
    String? url;
    try {
      url = await _iosChannel
          .invokeMethod<String>('login', {'url': _authUrl})
          .timeout(_loginTimeout, onTimeout: () async {
        try {
          await _iosChannel.invokeMethod<void>('cancel');
        } catch (_) {}
        return timeoutMarker;
      });
    } on MissingPluginException {
      return 'Не удалось открыть окно входа VK на этом устройстве.';
    } on PlatformException catch (error) {
      return 'Не удалось войти в VK: ${error.message ?? error.code}';
    } catch (error) {
      return 'Не удалось открыть окно входа VK: $error';
    }

    if (url == timeoutMarker) {
      return 'Время ожидания входа в VK истекло '
          '(${_loginTimeout.inMinutes} мин). Попробуйте снова.';
    }
    if (url == null || url.trim().isEmpty) {
      return 'Окно входа VK закрыто до завершения авторизации.';
    }
    final capture = parseVkAuthUrl(url);
    if (capture == null) {
      return 'VK вернул неожиданный ответ. Попробуйте войти ещё раз.';
    }
    if (capture.hasToken) {
      return save(capture.accessToken!);
    }
    if (capture.hasError) {
      final description = capture.errorDescription ?? '';
      return 'VK отклонил вход (${capture.error}): $description'.trim();
    }
    if (capture.hasCode) {
      return 'VK вернул код подтверждения вместо токена. Повторите вход.';
    }
    return 'VK не выдал токен за два прохода входа. Попробуйте ещё раз.';
  }

  static Future<String?> save(String token) async {
    token = token.trim();

    final secureIssue = await _writeSecure(token);
    if (secureIssue == null) {
      lastNotice = null;
      await _deleteFallback();
      return null;
    }

    final file = _fallbackFile;
    if (file == null) {
      lastNotice = null;
      return 'Не удалось сохранить токен VK в связке ключей: $secureIssue';
    }

    try {
      await file.parent.create(recursive: true);
      await file.writeAsString(token, flush: true);
      lastNotice =
          'Системное хранилище недоступно ($secureIssue). Токен VK сохранён '
          'в файл ${file.path}.';
      return null;
    } catch (error) {
      lastNotice = null;
      return 'Не удалось сохранить токен VK: $error';
    }
  }

  static Future<String?> _writeSecure(String token) async {
    try {
      await _storage.write(key: _key, value: token);
      return null;
    } catch (error) {
      return _describeStorageError(error);
    }
  }

  static Future<({String? token, String? issue})> readWithStatus() async {
    String? secureIssue;
    try {
      final token = await _storage.read(key: _key);
      if (token != null && token.trim().isNotEmpty) {
        return (token: token.trim(), issue: null);
      }
    } catch (error) {
      secureIssue = _describeStorageError(error);
    }

    final file = _fallbackFile;
    if (file != null) {
      try {
        if (await file.exists()) {
          final token = (await file.readAsString()).trim();
          if (token.isEmpty) return (token: null, issue: secureIssue);

          if (await _writeSecure(token) == null) {
            await file.delete();
          }
          return (token: token, issue: null);
        }
      } catch (_) {}
    }
    return (token: null, issue: secureIssue);
  }

  static Future<String?> get() async => (await readWithStatus()).token;

  static Future<bool> has() async {
    final read = await readWithStatus();
    return read.token != null && read.token!.isNotEmpty;
  }

  static String _describeStorageError(Object error) {
    if (error is PlatformException) {
      return '${error.code}: ${error.message ?? 'без описания'}';
    }
    return error.toString();
  }

  static Future<void> _deleteFallback() async {
    final file = _fallbackFile;
    if (file == null) return;
    try {
      if (await file.exists()) await file.delete();
    } catch (_) {}
  }

  static Future<bool> delete() async {
    var ok = true;
    try {
      await _storage.delete(key: _key);
    } catch (_) {
      ok = false;
    }
    try {
      await _deleteFallback();
    } catch (_) {
      ok = false;
    }
    return ok;
  }
}
