import 'dart:convert';
import 'dart:io';

import 'package:flutter_secure_storage/flutter_secure_storage.dart';
import 'package:path_provider/path_provider.dart';

/// Локальный профиль пользователя: ник и аватар (base64 JPEG 128 px).
class UserProfile {
  const UserProfile({
    this.nickname = '',
    this.avatar = '',
    this.bio = '',
  });

  final String nickname;
  final String avatar;
  final String bio;

  bool get isConfigured => nickname.trim().isNotEmpty;

  Map<String, dynamic> toJson() => {
        'nickname': nickname,
        'avatar': avatar,
        'bio': bio,
      };

  factory UserProfile.fromJson(Map<String, dynamic> json) {
    return UserProfile(
      nickname: json['nickname'] as String? ?? '',
      avatar: json['avatar'] as String? ?? '',
      bio: json['bio'] as String? ?? '',
    );
  }
}

/// Метаданные личного чата (друг + тот же постоянный звонок/комната).
class PersonalChatMeta {
  const PersonalChatMeta({
    required this.roomId,
    this.title = '',
    this.avatar = '',
  });

  final String roomId;
  final String title;
  final String avatar;

  Map<String, dynamic> toJson() => {
        'room_id': roomId,
        'title': title,
        'avatar': avatar,
      };

  factory PersonalChatMeta.fromJson(Map<String, dynamic> json) {
    return PersonalChatMeta(
      roomId: json['room_id'] as String? ?? '',
      title: json['title'] as String? ?? '',
      avatar: json['avatar'] as String? ?? '',
    );
  }
}

/// Простое локальное хранилище профиля и списка личных чатов.
/// Пароли личных комнат хранятся в системном защищённом хранилище
/// (Windows DPAPI / Android Keystore / iOS Keychain), чтобы комната
/// переподключалась автоматически без ввода пароля.
class ProfileStore {
  static const _passwordsKey = 'volna_personal_passwords_v1';
  static const _secure = FlutterSecureStorage();

  static UserProfile profile = const UserProfile();
  static final Map<String, PersonalChatMeta> personal = {};
  static String lastPersonalRoomId = '';
  static bool backgroundEnabled = false;
  static bool backgroundPromptShown = false;
  static bool loaded = false;

  static Future<File> _file() async {
    final dir = await getApplicationSupportDirectory();
    if (!await dir.exists()) {
      await dir.create(recursive: true);
    }
    return File('${dir.path}${Platform.pathSeparator}volna_local.json');
  }

  static Future<void> load() async {
    try {
      final file = await _file();
      if (await file.exists()) {
        final raw = jsonDecode(await file.readAsString());
        if (raw is Map<String, dynamic>) {
          final rawProfile = raw['profile'];
          if (rawProfile is Map<String, dynamic>) {
            profile = UserProfile.fromJson(rawProfile);
          }
          personal.clear();
          final rawPersonal = raw['personal'];
          if (rawPersonal is Map<String, dynamic>) {
            for (final entry in rawPersonal.values) {
              if (entry is Map<String, dynamic>) {
                final meta = PersonalChatMeta.fromJson(entry);
                if (meta.roomId.isNotEmpty) personal[meta.roomId] = meta;
              }
            }
          }
          lastPersonalRoomId = raw['last_personal_room_id'] as String? ?? '';
          if (!personal.containsKey(lastPersonalRoomId)) {
            lastPersonalRoomId =
                personal.isEmpty ? '' : personal.keys.last;
          }
          backgroundEnabled = raw['background_enabled'] as bool? ?? false;
          backgroundPromptShown =
              raw['background_prompt_shown'] as bool? ?? false;
        }
      }
    } catch (_) {
      // Повреждённый/недоступный файл не должен мешать запуску приложения.
    }
    loaded = true;
  }

  static Future<void> _saveFile() async {
    try {
      final file = await _file();
      final tmp = File('${file.path}.tmp');
      final data = jsonEncode({
        'profile': profile.toJson(),
        'personal': personal.map((key, value) => MapEntry(key, value.toJson())),
        'last_personal_room_id': lastPersonalRoomId,
        'background_enabled': backgroundEnabled,
        'background_prompt_shown': backgroundPromptShown,
      });
      await tmp.writeAsString(data, flush: true);
      await tmp.rename(file.path);
    } catch (_) {}
  }

  static Future<void> saveProfile(UserProfile value) async {
    profile = value;
    await _saveFile();
  }

  static Future<void> setBackgroundSettings({
    bool? enabled,
    bool? promptShown,
  }) async {
    if (enabled != null) backgroundEnabled = enabled;
    if (promptShown != null) backgroundPromptShown = promptShown;
    await _saveFile();
  }

  static Future<Map<String, String>> _readPasswords() async {
    try {
      final raw = await _secure.read(key: _passwordsKey);
      if (raw == null || raw.isEmpty) return {};
      final decoded = jsonDecode(raw);
      if (decoded is Map<String, dynamic>) {
        return decoded.map((key, value) => MapEntry(key, '$value'));
      }
    } catch (_) {}
    return {};
  }

  static Future<void> _writePasswords(Map<String, String> passwords) async {
    try {
      await _secure.write(key: _passwordsKey, value: jsonEncode(passwords));
    } catch (_) {}
  }

  static Future<void> setPersonal({
    required String roomId,
    String? title,
    String? avatar,
    String? password,
    bool makeLast = true,
  }) async {
    final previous = personal[roomId];
    final nextTitle = (title ?? previous?.title ?? '').trim();
    final nextAvatar = avatar ?? previous?.avatar ?? '';
    personal[roomId] = PersonalChatMeta(
      roomId: roomId,
      title: nextTitle,
      avatar: nextAvatar,
    );
    if (makeLast) lastPersonalRoomId = roomId;
    await _saveFile();
    if (password != null) {
      final passwords = await _readPasswords();
      passwords[roomId] = password;
      await _writePasswords(passwords);
    }
  }

  static Future<void> updatePersonalMeta({
    required String roomId,
    String? title,
    String? avatar,
  }) async {
    await setPersonal(
      roomId: roomId,
      title: title,
      avatar: avatar,
      makeLast: false,
    );
  }

  static Future<void> removePersonal(String roomId) async {
    personal.remove(roomId);
    if (lastPersonalRoomId == roomId) {
      lastPersonalRoomId = personal.isEmpty ? '' : personal.keys.last;
    }
    await _saveFile();
    final passwords = await _readPasswords();
    if (passwords.remove(roomId) != null) {
      await _writePasswords(passwords);
    }
  }

  static Future<String?> personalPassword(String roomId) async {
    final passwords = await _readPasswords();
    return passwords[roomId];
  }

  static Future<void> setLastPersonal(String roomId) async {
    if (!personal.containsKey(roomId)) return;
    lastPersonalRoomId = roomId;
    await _saveFile();
  }

  /// Нормализованное имя собеседника для сравнения личных чатов.
  static String normalizeFriendTitle(String value) =>
      value.trim().toLowerCase().replaceAll(RegExp(r'\s+'), ' ');

  /// Служебные названия пустого личного чата, пока собеседник не появился.
  static bool isGenericPersonalTitle(String title) {
    const generic = {'', 'личный чат', 'друг', 'чат', 'участник'};
    return generic.contains(normalizeFriendTitle(title));
  }

  /// Ищет уже существующий личный чат с тем же собеседником (по нику или
  /// совпадающему аватару). Возвращает roomId найденного чата.
  static String? personalRoomIdForFriend({
    String? title,
    String? avatar,
    String? exceptRoomId,
  }) {
    final wantedTitle = normalizeFriendTitle(title ?? '');
    final wantedAvatar = (avatar ?? '').trim();
    final titleUsable = !isGenericPersonalTitle(wantedTitle);
    for (final entry in personal.entries) {
      if (entry.key == exceptRoomId) continue;
      final otherTitle = normalizeFriendTitle(entry.value.title);
      final otherAvatar = entry.value.avatar.trim();
      if (titleUsable &&
          !isGenericPersonalTitle(otherTitle) &&
          otherTitle == wantedTitle) {
        return entry.key;
      }
      if (wantedAvatar.isNotEmpty &&
          otherAvatar.isNotEmpty &&
          otherAvatar == wantedAvatar) {
        return entry.key;
      }
    }
    return null;
  }
}
