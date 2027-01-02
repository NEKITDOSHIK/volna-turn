# Волна

**Волна** — мессенджер с личными и групповыми комнатами для Windows, iOS и
Android. Трафик идёт через обычный VK-звонок (TURN-серверы VK), без VPN.
Сообщения шифруются на устройствах участников сквозным шифрованием (E2EE):
VK, хост и ретрансляторы видят только зашифрованные пакеты.

<p align="center">
  <img src="app/assets/icon.png" alt="Волна" width="128" height="128">
</p>

## Возможности

- **Комнаты по ссылке VK-звонка.** Владелец создаёт комнату с паролем,
  участники подключаются по ссылке, нику и паролю.
- **Работа без входа в VK.** Аккаунт VK не нужен: звонок создаётся и
  открывается через гостевой доступ VK Teams.
- **Ручное подтверждение участников.** Владелец впускает каждого нового
  участника вручную; в комнате до 20 человек, включая владельца.
- **Сквозное шифрование.** Кадры `MGS1` шифруются AES-256-GCM; ключ комнаты
  передаётся новым участникам в конверте X25519 + AES-GCM.
- **Зашифрованная локальная история.** История комнаты хранится на устройстве
  в зашифрованном виде; новые участники получают её от владельца.
- **«Отключиться» стирает данные.** Выход из комнаты удаляет её локальные
  данные с устройства; для повторного входа снова нужен пароль.
- **Windows, iOS и Android.** Единый Flutter-интерфейс и общее Rust-ядро.

## Как это работает

1. Приложение получает анонимный гостевой доступ VK Teams:
   `rapi/auth/guest` → `wim/aim/startSession` → `rapi/okcalls/getAuthToken`
   → `auth.anonymLogin`. Личный аккаунт VK, OAuth и cookies не используются.
2. Через гостевую сессию запрашивается VK-звонок и TURN-доступ:
   `vchat.startConversation` (владелец, с `createJoinLink`) или
   `vchat.joinConversationByLink` (участник). Владелец получает ссылку
   `vk.com/call/join/<hash>`.
3. Сигналинг идёт через VK Calls WebSocket (`custom-data`) запечатанными
   конвертами, данные — через TURN-ретрансляторы VK (relay-to-relay).
4. Владелец — центр звезды: подтверждает заявки, рассылает участникам ключ
   комнаты и историю.
5. Сообщения шифруются и расшифровываются только на устройствах участников.

## Платформы

- Windows 10/11 x64;
- iPhone и iPad с iOS/iPadOS 15.0+;
- Android 7.0+ (API 24+), arm64 / armv7 / x86_64.

Аккаунт VK не требуется — достаточно интернет-соединения.

## Сборка

### Windows

Нужны Flutter SDK, Rust 1.97+ и Visual Studio 2022 с рабочей нагрузкой C++.

```cmd
cd app
flutter pub get
flutter build windows --release
```

### Android

Нужны Flutter SDK, Rust с Android-целями, Android SDK (compileSdk 36, NDK
28.2.13676358) и JDK 17. Cargokit собирает Rust-ядро и при необходимости
доустанавливает NDK; Gradle-обёртка скачает Gradle 8.14.3 (AGP 8.12.0).

```bash
rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
cd app
flutter pub get
flutter build apk --release
# APK: build/app/outputs/flutter-apk/app-release.apk
```

APK подписывается debug-ключом, чтобы его можно было сразу установить на
телефон. Для публикации в Google Play нужен собственный release-keystore.

### iOS

Нужны macOS, Xcode 16+, CocoaPods, Flutter SDK, Rust 1.97+ с iOS-целями и
CMake.

```bash
rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios
cd app
flutter pub get
flutter build ios --release --no-codesign   # сборка без подписи
flutter build ipa --release                 # IPA с подписью
```

### Тесты

```cmd
cd core
cargo test --lib
```

```cmd
cd app
flutter test
```

## GitHub Actions и релизы

Workflow `.github/workflows/ios.yml` (**Build & Release (Windows + iOS +
Android)**) собирает все три платформы:

- `volna-windows-x64.zip` — Windows-сборка (`volna.exe` с DLL и `data`);
- `volna-ios-unsigned.ipa` — неподписанный IPA для iPhone/iPad;
- `volna-android.apk` — APK для Android.

Для релиза достаточно запушить тег вида `v0.4` — workflow соберёт Windows,
iOS и Android и создаст (или обновит) GitHub Release с этими файлами:

```bash
git tag v0.4
git push origin v0.4
```

Для создания релиза у workflow должно быть право записи: в репозитории
**Settings → Actions → General → Workflow permissions** включите
**Read and write permissions**.

## Установка

- **Windows:** распакуйте `volna-windows-x64.zip` и запустите `volna.exe`
  (рядом должны лежать DLL и папка `data`).
- **Android:** установите `volna-android.apk`, разрешив установку из
  неизвестных источников, или выполните
  `adb install -r volna-android.apk`.
- **iOS:** подпишите `volna-ios-unsigned.ipa` своим Apple ID через
  [Sideloadly](https://sideloadly.io/) или AltStore и установите на iPhone.
  Для бесплатного Apple ID приложение работает 7 дней, затем нужна
  переподпись; включите режим разработчика (iOS 16+: «Настройки →
  Конфиденциальность и безопасность → Режим разработчика») и доверьте профилю
  («Настройки → Основные → VPN и управление устройством»).

## Где хранятся данные

- **Windows:** `%LOCALAPPDATA%\Volna\chat\<room_id>\room.enc`
  (переопределяется переменной окружения `VOLNA_CHAT_DIR`).
- **iOS:** `<песочница приложения>/Library/Application Support/Volna/chat/<room_id>/room.enc`.
- **Android:** `/data/user/0/ru.volna.volna/files/Volna/chat/<room_id>/room.enc`.
- **Кэш гостевого доступа VK Teams:** `.vk_teams_cache.enc` и локальный ключ
  `.vk_teams_key.bin` в каталоге данных чата.
- Пароль комнаты и ключ комнаты не передаются в VK и не хранятся на диске в
  открытом виде.

## Структура проекта

```
core/                    Rust-ядро (crate volna-core)
  src/rooms/             комнаты, E2EE, формат кадров MGS1, хранилище, директор комнат
  src/vk/                VK Calls API, гостевой доступ VK Teams, TURN-учётные данные
  src/net/               TURN/STUN-клиент, DNS, пакеты и очереди
  src/support/           логирование и служебные утилиты
app/                     Flutter-приложение «Волны»
  lib/main.dart          точка входа
  lib/rooms/             экран комнат (лобби и сессия)
  lib/ui/                палитра, тема и виджеты
  lib/bridge/            инициализация Rust-ядра
  lib/vk/                вспомогательный OAuth VK
  rust/                  мост Flutter ↔ Rust (flutter_rust_bridge)
  rust_builder/          Cargokit-сборка Rust: windows/, ios/, android/
  windows/               Windows-раннер
  ios/                   iOS-раннер
  android/               Android-раннер
  test/                  тесты фронтенда
```

## Ограничения

- Гостевой доступ VK Teams: локальные лимиты — до 40 попыток создания звонка
  за 10 минут и не чаще одной попытки в 2 секунды; после неоднозначной
  ошибки сети повтор возможен через минуту.
- TURN-аллокации только по IPv4; IPv6-адреса TURN отклоняются.
- На двух участников VK обычно выбирает прямую топологию, на трёх и более —
  серверную (SFU).
