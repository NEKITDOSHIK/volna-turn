import 'package:flutter_test/flutter_test.dart';
import 'package:volna/services/vk_oauth.dart';

void main() {
  group('parseVkAuthUrl', () {
    test('распознаёт access_token во фрагменте', () {
      final capture = parseVkAuthUrl(
        'https://oauth.vk.ru/blank.html#access_token=abc123&expires_in=0&user_id=42',
      );
      expect(capture, isNotNull);
      expect(capture!.hasToken, isTrue);
      expect(capture.accessToken, 'abc123');
      expect(capture.expiresIn, '0');
      expect(capture.userId, '42');
      expect(capture.silentToken, isFalse);
    });

    test('распознаёт ошибку и описание с плюсами', () {
      final capture = parseVkAuthUrl(
        'https://oauth.vk.ru/blank.html#error=access_denied'
        '&error_description=User+denied+access',
      );
      expect(capture, isNotNull);
      expect(capture!.hasError, isTrue);
      expect(capture.error, 'access_denied');
      expect(capture.errorDescription, 'User denied access');
      expect(capture.hasToken, isFalse);
    });

    test('распознаёт код подтверждения в query', () {
      final capture = parseVkAuthUrl(
        'https://oauth.vk.ru/blank.html?code=confirm-code',
      );
      expect(capture, isNotNull);
      expect(capture!.hasCode, isTrue);
      expect(capture.code, 'confirm-code');
    });

    test('отмечает silent_token во фрагменте и payload', () {
      final direct = parseVkAuthUrl(
        'https://oauth.vk.ru/blank.html#type=silent_token&silent_token=xyz',
      );
      expect(direct, isNotNull);
      expect(direct!.silentToken, isTrue);
      expect(direct.hasToken, isFalse);

      final payload = parseVkAuthUrl(
        'https://oauth.vk.ru/blank.html#payload=%7B%22type%22%3A%22silent_token%22%7D',
      );
      expect(payload, isNotNull);
      expect(payload!.silentToken, isTrue);
    });

    test('игнорирует чужие домены', () {
      expect(
        parseVkAuthUrl('https://evil.example/blank.html#access_token=abc'),
        isNull,
      );
    });

    test('страница авторизации без колбэка не считается результатом', () {
      final capture = parseVkAuthUrl(
        'https://oauth.vk.ru/authorize?client_id=7793118&response_type=token',
      );
      expect(capture, isNotNull);
      expect(capture!.hasToken, isFalse);
      expect(capture.hasError, isFalse);
      expect(capture.hasCode, isFalse);
      expect(capture.silentToken, isFalse);
    });
  });

  test('unwrapEvaluatedUrl снимает кавычки и экранирование', () {
    expect(
      unwrapEvaluatedUrl(
        '"https:\\/\\/oauth.vk.ru\\/blank.html#access_token=abc"',
      ),
      'https://oauth.vk.ru/blank.html#access_token=abc',
    );
  });
}
