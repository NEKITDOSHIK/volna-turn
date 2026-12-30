# Волна — интерфейс

Flutter-интерфейс мессенджера «Волна» для Windows и iOS.

- Windows: `flutter build windows --release` (подробности — в корневом `README.md`).
- iOS (только на macOS с Xcode): `flutter build ios --release --no-codesign`
  или `flutter build ipa --release`.
- Тесты разбора OAuth-колбэка VK: `flutter test`.

Rust-ядро (`../backend`, crate `volna-core`) подключается через
`flutter_rust_bridge`; сборку Rust для Windows и iOS ведёт Cargokit
(`rust_builder/`).
