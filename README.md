# Волна

**Волна** — оригинальный мессенджер для Windows и iPhone (iOS): личные и
групповые комнаты, трафик которых проходит через обычный VK-звонок
(TURN-серверы VK), без VPN. Сообщения шифруются на устройствах участников
сквозным шифрованием (E2EE), а VK, хост и ретрансляторы видят только
зашифрованные пакеты.

<p align="center">
  <img src="frontend/assets/icon.png" alt="Волна" width="128" height="128">
</p>

## Возможности

- **Комната по ссылке VK-звонка.** Владелец создаёт комнату с паролем
  (не короче 4 символов), остальные подключаются по ссылке на звонок, нику и
  паролю.
- **Ручное подтверждение участников.** Владелец впускает каждого нового
  участника вручную; в комнате до 20 человек, включая владельца.
- **Сквозное шифрование.** Сообщения передаются кадрами `MGS1` (AES-256-GCM,
  AAD привязан к комнате, отправителю и номеру кадра). Ключ комнаты выдаётся
  новым участникам в конверте X25519 + AES-GCM.
- **Зашифрованная локальная история.** История комнаты хранится на диске в
  зашифрованном виде (AES-256-GCM, ключ из пароля комнаты через PBKDF2).
  Сохранённые комнаты можно открыть в лобби по паролю.
- **История для новых участников.** При входе в комнату участник получает
  историю сообщений от владельца.
- **«Отключиться» стирает данные.** Выход из комнаты удаляет все её локальные
  данные с устройства; для повторного входа снова нужен пароль.
- **Работа без входа в VK.** Аккаунт VK не нужен: звонок создаётся и
  открывается через гостевой доступ VK Teams (`u.myteam.vmailru.net` +
  `calls.okcdn.ru`), как в WDTT-Plus v22. Гостевой доступ хранится локально в
  зашифрованном кэше; действуют локальные ограничения частоты попыток.

## Как это работает

1. Приложение получает анонимный гостевой доступ VK Teams:
   `rapi/auth/guest` → `wim/aim/startSession` → `rapi/okcalls/getAuthToken`
   → `auth.anonymLogin` с ключом приложения VK Teams. Личный аккаунт VK,
   OAuth и cookies не используются.
2. Через гостевую сессию запрашивается VK-звонок и TURN-доступ:
   `vchat.startConversation` (владелец, с `createJoinLink`) или
   `vchat.joinConversationByLink` (участник) — оба участника попадают в один
   и тот же звонок, а владелец получает ссылку `vk.com/call/join/<hash>`.
3. Сигналинг идёт через VK Calls WebSocket (`custom-data`) запечатанными
   конвертами; данные — через TURN-ретрансляторы VK (relay-to-relay).
4. Владелец — центр звезды: он подтверждает заявки, рассылает участникам
   ключ комнаты и историю.
5. Сообщения шифруются и расшифровываются только на устройствах участников.

## Требования

- Windows 10/11 x64.
- iPhone или iPad с iOS/iPadOS 15.0+.
- Аккаунт VK не требуется — достаточно интернет-соединения.
- Для сборки под Windows: Flutter SDK (Dart 3.12+), Rust 1.97+,
  Visual Studio 2022 с рабочей нагрузкой C++.
- Для сборки под iOS: macOS с Xcode 16+, CocoaPods, Flutter SDK, Rust 1.97+
  с iOS-целями и CMake (нужен для сборки `aws-lc-sys` в составе TLS-стека).

## Сборка

### Windows

```cmd
cd frontend
flutter pub get
flutter build windows --release
```

### iOS (только на macOS)

На Windows собрать `.ipa` нельзя: нужны Xcode и CocoaPods. На Mac выполните:

```bash
rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios
# при необходимости: brew install cmake cocoapods
cd frontend
flutter pub get          # на macOS создаёт Podfile и подключает rust_lib_frontend
# Сборка без подписи (проверка компиляции; Flutter сам запустит pod install):
flutter build ios --release --no-codesign
# Или IPA с подписью (нужен Apple Developer Team):
flutter build ipa --release
# Для запуска из Xcode откройте ios/Runner.xcworkspace
```

Как устроена iOS-сборка:

- Rust-ядро собирает Cargokit: podspec `rust_builder/ios/rust_lib_frontend.podspec`
  запускает `cargokit/build_pod.sh ../../rust rust_lib_frontend` и подключает
  статическую библиотеку `librust_lib_frontend.a` (флаг `-force_load`).
  При первой сборке Cargo скачает и скомпилирует зависимости, включая
  `aws-lc-sys` (нужен CMake).
- Необязательный запасной OAuth-вход VK (в текущем интерфейсе не
  используется) на iOS — нативный `WKWebView` (`VolnaVkAuth` в
  `ios/Runner/AppDelegate.swift`), общается с Dart по каналу
  `ru.volna/vk_auth`; токен хранится в Keychain через `flutter_secure_storage`.
  Основной режим — гостевой доступ VK Teams — работает без входа в VK.
- Интерфейс адаптивный: при ширине меньше 900 логических пикселей лобби и
  комната перестраиваются в одну колонку, а участники и заявки открываются
  вкладкой.
- Перед установкой на iPhone в Xcode (`ios/Runner.xcworkspace`) выберите
  Team для Runner; bundle id по умолчанию — `ru.volna.volna`.

> Проверка сборки iOS на Windows невозможна; инструкция рассчитана на
> выполнение на Mac с Xcode.

#### Сборка и релизы через GitHub Actions

В репозитории есть workflow `.github/workflows/ios.yml` (**Build & Release
(Windows + iOS)**). Он собирает обе платформы:

- `volna-windows-x64.zip` — готовая Windows-сборка (`volna.exe` с DLL и `data`);
- `volna-ios-unsigned.ipa` — неподписанный IPA для iPhone/iPad (iOS 15+).

Артефакты обоих запусков доступны на вкладке **Actions** после завершения
сборки. Для создания релиза достаточно запушить тег вида `v0.3` — workflow
соберёт Windows и iOS и создаст (или обновит) GitHub Release `Волна v0.3`
с обоими файлами в разделе **Releases**:

```bash
git tag v0.3
git push origin v0.3
```

Для создания релиза у workflow должно быть право записи: в репозитории
**Settings → Actions → General → Workflow permissions** включите
**Read and write permissions** (если релиз не создался из-за `403`).

Установка на iPhone с Windows: подключите iPhone по кабелю, установите
   [Sideloadly](https://sideloadly.io/) и выберите скачанный `.ipa`. Sideloadly
   подпишет его вашим Apple ID (для бесплатного аккаунта приложение работает
   7 дней, затем нужно переподписать). На iPhone понадобится включить режим
   разработчика (iOS 16+: «Настройки → Конфиденциальность и безопасность →
   Режим разработчика») и доверять профилю («Настройки → Основные → VPN и
   управление устройством»).

Для постоянной подписи и установки без 7-дневного ограничения нужен платный
Apple Developer Program; тогда в Xcode/CI используется сертификат и
provisioning profile вашей команды.

Тесты ядра:

```cmd
cd backend
cargo test --lib
```

Тесты фронтенда (разбор OAuth-колбэка VK):

```cmd
cd frontend
flutter test
```

## Где хранятся данные

- Windows: зашифрованные комнаты —
  `%LOCALAPPDATA%\Volna\chat\<room_id>\room.enc` (переопределяется переменной
  окружения `VOLNA_CHAT_DIR`). Рядом лежит `summary.json` только с
  несекретными метаданными для списка в лобби.
- iOS: зашифрованные комнаты —
  `<песочница приложения>/Library/Application Support/Volna/chat/<room_id>/room.enc`.
- Гостевой доступ VK Teams: зашифрованный кэш `.vk_teams_cache.enc` и
  локальный ключ `.vk_teams_key.bin` в каталоге данных чата (на Windows —
  `%LOCALAPPDATA%\Volna\chat`, на iOS — `Library/Application Support/Volna/chat`).
- Необязательный OAuth-вход VK (если используется запасной путь): защищённое
  хранилище ОС (на iOS — Keychain; резервный файл `%APPDATA%\Volna\vk_token`
  есть только на десктопе), данные WebView2 — `%LOCALAPPDATA%\Volna\vk_auth_data`.
- Токен VK, пароль комнаты и ключ комнаты не передаются в VK и не попадают в
  открытом виде на диск.

## Структура проекта

```
backend/                 Rust-ядро (crate volna-core)
  chat/                  комнаты, E2EE, локальное хранилище, VK API
  chat_protocol.rs       формат кадров MGS1
  turn*.rs, packet.rs,   компактный TURN-клиент и транспорт
  stun_codec.rs, dns.rs
frontend/                Flutter-интерфейс «Волны»
  lib/main.dart          точка входа
  lib/theme/             палитра и тема
  lib/widgets/           оригинальные элементы интерфейса (знак, карточки, кнопки)
  lib/screens/           экран комнат (лобби и сессия)
  lib/services/          инициализация ядра, OAuth VK
  rust/                  мост Flutter ↔ Rust (flutter_rust_bridge)
  rust_builder/          Cargokit-сборка Rust: windows/ и ios/ (podspec)
  windows/               Windows-раннер (volna.exe, иконка, метаданные)
  ios/                   iOS-раннер (WKWebView-вход VK, иконки, LaunchScreen)
  test/                  тесты разбора OAuth-колбэка VK
```

## Ограничения

- Вход в VK не нужен: используется гостевой доступ VK Teams. Локальные
  ограничения — до 40 попыток создания звонка за 10 минут и не чаще одной
  попытки в 2 секунды; после неоднозначной ошибки сети повтор возможен через
  минуту.
- TURN-аллокации только по IPv4; IPv6-адреса TURN отклоняются.
- На двух участников VK обычно выбирает прямую топологию, на трёх и более —
  серверную (SFU).

## Лицензия

Низкоуровневые модули транспорта и VK-сигналинга сохраняют заголовки
`SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0` и уведомления авторов.
