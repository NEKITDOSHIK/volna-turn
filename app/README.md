# Волна — интерфейс

Flutter-интерфейс мессенджера «Волна» для Windows, iOS и Android.

- Windows: `flutter build windows --release` (подробности — в корневом `README.md`).
- Android: `flutter build apk --release` (нужны Android SDK/NDK и JDK 17).
- iOS (только на macOS с Xcode): `flutter build ios --release --no-codesign`
  или `flutter build ipa --release`.
- Тесты разбора OAuth-колбэка VK: `flutter test`.

Rust-ядро (`../core`, crate `volna-core`) подключается через
`flutter_rust_bridge`; сборку Rust для Windows, iOS и Android ведёт Cargokit
(`rust_builder/`).
