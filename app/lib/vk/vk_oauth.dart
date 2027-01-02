import 'dart:io';

/// Результат, который VK возвращает в окно OAuth после входа.
class VkAuthCapture {
  const VkAuthCapture({
    required this.host,
    required this.path,
    required this.keys,
    this.accessToken,
    this.code,
    this.error,
    this.errorDescription,
    this.silentToken = false,
    this.expiresIn,
    this.userId,
  });

  final String host;
  final String path;
  final List<String> keys;
  final String? accessToken;
  final String? code;
  final String? error;
  final String? errorDescription;
  final bool silentToken;
  final String? expiresIn;
  final String? userId;

  bool get hasToken => accessToken != null && accessToken!.isNotEmpty;
  bool get hasCode => code != null && code!.isNotEmpty;
  bool get hasError => error != null && error!.isNotEmpty;

  /// Короткое описание для журнала — без значений токенов.
  String get debugSummary {
    final parts = <String>[
      'host=$host',
      'path=$path',
      if (hasToken) 'token=yes',
      if (hasError) 'error=$error',
      if (hasCode) 'code=yes',
      if (silentToken) 'silent=yes',
      'keys=${keys.join(',')}',
    ];
    return parts.join(' ');
  }
}

/// Ошибка VK, переданная из JS-хука WebView строкой `[net]`.
class VkNetIssue {
  const VkNetIssue({
    required this.code,
    this.subcode,
    this.message = '',
    this.text = '',
  });

  final int code;
  final int? subcode;
  final String message;
  final String text;

  String get detail => text.isNotEmpty ? text : message;
  bool get isFloodControl => code == 9;
  bool get isPasskeyRequired => code == 5 && subcode == 1108;
  bool get isAccountBlocked =>
      '$message $text'.toLowerCase().contains('user is blocked');
}

/// Снимает JSON-кавычки и экранирование `evaluateJavaScript`.
String unwrapEvaluatedUrl(String raw) {
  var value = raw.trim();
  if (value.length >= 2) {
    final first = value[0];
    final last = value[value.length - 1];
    if ((first == '"' && last == '"') || (first == "'" && last == "'")) {
      value = value.substring(1, value.length - 1);
    }
  }
  return value.replaceAll(r'\"', '"').replaceAll(r'\/', '/');
}

bool isVkHost(String host) {
  final value = host.toLowerCase();
  return value == 'vk.com' ||
      value.endsWith('.vk.com') ||
      value == 'vk.ru' ||
      value.endsWith('.vk.ru');
}

VkAuthCapture? parseVkAuthUrl(String raw) {
  final value = unwrapEvaluatedUrl(raw);
  final uri = Uri.tryParse(value);
  if (uri == null || uri.host.isEmpty || !isVkHost(uri.host)) return null;

  final hashAt = value.indexOf('#');
  final beforeFragment = hashAt >= 0 ? value.substring(0, hashAt) : value;
  final fragment = hashAt >= 0 ? value.substring(hashAt + 1) : '';
  final queryAt = beforeFragment.indexOf('?');
  final query = queryAt >= 0 ? beforeFragment.substring(queryAt + 1) : '';

  final params = <String, String>{};
  _readPairs(query, params);
  _readPairs(fragment, params);
  if (params.isEmpty) return null;

  final payload = params['payload'];
  return VkAuthCapture(
    host: uri.host,
    path: uri.path,
    keys: params.keys.toList(growable: false),
    accessToken: _nonEmpty(params['access_token']),
    code: _nonEmpty(params['code']),
    error: _nonEmpty(params['error']) ?? _nonEmpty(params['error_code']),
    errorDescription:
        _text(params['error_description']) ?? _text(params['error_msg']),
    silentToken:
        params.containsKey('silent_token') ||
        _looksSilent(payload) ||
        _looksSilent(params['type']) ||
        _looksSilent(fragment),
    expiresIn: _nonEmpty(params['expires_in']),
    userId: _nonEmpty(params['user_id']),
  );
}

VkNetIssue? parseVkNetIssue(String line) {
  if (!line.startsWith('[net]')) return null;
  final code = _intField(line, 'error_code') ?? _intField(line, 'code');
  if (code == null) return null;
  return VkNetIssue(
    code: code,
    subcode: _intField(line, 'error_subcode') ?? _intField(line, 'subcode'),
    message: _textField(line, 'msg') ?? '',
    text: _textField(line, 'text') ?? '',
  );
}

/// Каталог WebView2 с данными входа VK: `%LOCALAPPDATA%\Volna\<name>`.
String webviewDataDir(String name) {
  if (!Platform.isWindows) return name;
  final localAppData = Platform.environment['LOCALAPPDATA'];
  final base = (localAppData == null || localAppData.isEmpty)
      ? Directory.systemTemp.path
      : localAppData;
  return '$base${Platform.pathSeparator}Volna${Platform.pathSeparator}$name';
}

void _readPairs(String raw, Map<String, String> out) {
  if (raw.isEmpty) return;
  for (final part in raw.split('&')) {
    if (part.isEmpty) continue;
    final eq = part.indexOf('=');
    final key = _decode(eq < 0 ? part : part.substring(0, eq));
    if (key.isEmpty) continue;
    out[key] = _decode(eq < 0 ? '' : part.substring(eq + 1));
  }
}

String _decode(String value) {
  try {
    return Uri.decodeComponent(value);
  } catch (_) {
    return value;
  }
}

String? _nonEmpty(String? value) {
  final trimmed = value?.trim();
  return (trimmed == null || trimmed.isEmpty) ? null : trimmed;
}

String? _text(String? value) => _nonEmpty(value)?.replaceAll('+', ' ');

final RegExp _silentType = RegExp(
  r'''\\?["']?type\\?["']?\s*[:=]\s*\\?["']?silent_token''',
  caseSensitive: false,
);

bool _looksSilent(String? value) =>
    value != null && _silentType.hasMatch(value);

int? _intField(String line, String name) {
  final match = RegExp('\\b$name=(\\d+)').firstMatch(line);
  return match == null ? null : int.tryParse(match.group(1)!);
}

String? _textField(String line, String name) {
  final match = RegExp('\\b$name=(.*?)(?=\\s+[a-z_]+=|\$)').firstMatch(line);
  return match?.group(1)?.trim();
}
