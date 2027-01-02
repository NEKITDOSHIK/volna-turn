import 'dart:io';

import 'package:flutter/services.dart';
import 'package:local_notifier/local_notifier.dart';

/// Мост к нативной фоновой работе и системным уведомлениям:
/// Android — foreground-service с постоянным уведомлением,
/// iOS — разрешение на уведомления и локальные уведомления,
/// Windows — in-app уведомления (методы возвращают false).
class BackgroundService {
  static const MethodChannel _channel = MethodChannel('ru.volna/background');
  static int _nextId = 2000;
  static Future<void>? _windowsSetup;

  static Future<void> _ensureWindowsNotifier() async {
    if (!Platform.isWindows) return;
    _windowsSetup ??= localNotifier
        .setup(appName: 'Волна', shortcutPolicy: ShortcutPolicy.requireCreate)
        .catchError((_) {});
    await _windowsSetup;
  }

  /// Доступно ли системное «жидкое стекло» (iOS 26+, Reduce Transparency выкл.).
  static Future<bool> isLiquidGlassEnabled() async {
    try {
      return await _channel.invokeMethod<bool>('liquidGlassEnabled') ?? false;
    } catch (_) {
      return false;
    }
  }

  static Future<bool> requestNotificationPermission() async {
    try {
      return await _channel.invokeMethod<bool>('requestNotificationPermission') ??
          false;
    } catch (_) {
      return false;
    }
  }

  static Future<bool> isNotificationPermissionGranted() async {
    try {
      return await _channel
              .invokeMethod<bool>('isNotificationPermissionGranted') ??
          false;
    } catch (_) {
      return false;
    }
  }

  /// Запускает фоновый режим; возвращает true, если платформа поддерживает
  /// постоянную фоновую работу (Android foreground service).
  static Future<bool> startBackground() async {
    try {
      return await _channel.invokeMethod<bool>('startBackground') ?? false;
    } catch (_) {
      return false;
    }
  }

  static Future<void> stopBackground() async {
    try {
      await _channel.invokeMethod<void>('stopBackground');
    } catch (_) {}
  }

  static Future<bool> showNotification({
    required String title,
    required String body,
  }) async {
    if (Platform.isWindows) {
      try {
        await _ensureWindowsNotifier();
        final notification = LocalNotification(title: title, body: body);
        await notification.show();
        return true;
      } catch (_) {
        return false;
      }
    }
    try {
      _nextId = 2000 + ((_nextId - 2000 + 1) % 5000);
      return await _channel.invokeMethod<bool>('showNotification', {
            'title': title,
            'body': body,
            'id': _nextId,
          }) ??
          false;
    } catch (_) {
      return false;
    }
  }
}
