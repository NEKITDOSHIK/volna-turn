import 'package:flutter/services.dart';

/// Мост к нативной фоновой работе и системным уведомлениям:
/// Android — foreground-service с постоянным уведомлением,
/// iOS — разрешение на уведомления и локальные уведомления,
/// Windows — in-app уведомления (методы возвращают false).
class BackgroundService {
  static const MethodChannel _channel = MethodChannel('ru.volna/background');
  static int _nextId = 2000;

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
