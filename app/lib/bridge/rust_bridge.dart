import 'dart:async';

import '../src/rust/frb_generated.dart';

/// Однократная инициализация Rust-ядра «Волны».
class RustBridge {
  RustBridge._();

  static Future<void>? _ready;

  static Future<void> ensureReady() {
    final existing = _ready;
    if (existing != null) return existing;
    final future = RustLib.init();
    _ready = future;
    unawaited(
      future.catchError((Object _) {
        if (identical(_ready, future)) _ready = null;
      }),
    );
    return future;
  }
}
