import 'dart:io';

import 'package:fc_native_video_thumbnail/fc_native_video_thumbnail.dart';
import 'package:file_picker/file_picker.dart';
import 'package:flutter/services.dart';
import 'package:gal/gal.dart';
import 'package:path_provider/path_provider.dart';

class VideoCompressResult {
  const VideoCompressResult({required this.path, required this.size});

  final String path;
  final int size;
}

/// Работа с медиа: сжатие видео перед отправкой, превью видео и сохранение
/// вложений в галерею/папку.
class MediaTools {
  static const MethodChannel _channel = MethodChannel('ru.volna/media');
  static final FcNativeVideoThumbnail _thumbnails = FcNativeVideoThumbnail();
  static final Map<String, Future<Uint8List?>> _thumbnailCache =
      <String, Future<Uint8List?>>{};

  /// Сжимает видео до 720p H.264/AAC на Android (Media3) и iOS
  /// (AVAssetExportSession). На Windows и при ошибке возвращает null —
  /// тогда отправляется оригинал.
  static Future<VideoCompressResult?> compressVideo(String path) async {
    if (!Platform.isAndroid && !Platform.isIOS) return null;
    try {
      final out = await _channel.invokeMethod<String>(
        'compressVideo',
        <String, dynamic>{'path': path},
      );
      if (out == null || out.isEmpty) return null;
      final file = File(out);
      if (!await file.exists()) return null;
      final size = await file.length();
      if (size <= 0) return null;
      return VideoCompressResult(path: out, size: size);
    } catch (_) {
      return null;
    }
  }

  /// JPEG-превью видео (нативный кадр). Результат кешируется по пути.
  static Future<Uint8List?> videoThumbnail(String path) {
    return _thumbnailCache.putIfAbsent(path, () async {
      try {
        return await _thumbnails.saveThumbnailToBytes(
          srcFile: path,
          width: 480,
          height: 320,
          format: 'jpeg',
          quality: 75,
        );
      } catch (_) {
        return null;
      }
    });
  }

  /// Сохраняет вложение: фото/видео — в галерею (на Windows — в папку
  /// «Загрузки/Волна»), документы и голосовые — в выбранную папку.
  /// Возвращает текст для пользователя или null, если сохранение отменено.
  static Future<String?> saveAttachment({
    required String path,
    required String name,
    required String mime,
    required String kind,
  }) async {
    final source = File(path);
    if (!await source.exists()) {
      throw StateError('Файл ещё не готов');
    }
    if (Platform.isWindows) {
      final downloads =
          await getDownloadsDirectory() ?? await getApplicationDocumentsDirectory();
      final dir = Directory('${downloads.path}${Platform.pathSeparator}Волна');
      await dir.create(recursive: true);
      final target = await _uniqueTarget(dir, name);
      await source.copy(target);
      return 'Сохранено в папку: $target';
    }
    if (kind == 'image' || kind == 'video') {
      try {
        if (kind == 'image') {
          await Gal.putImage(path, album: 'Волна');
        } else {
          await Gal.putVideo(path, album: 'Волна');
        }
      } on GalException {
        throw StateError(
          'Нет доступа к галерее. Разрешите доступ в настройках устройства.',
        );
      }
      return 'Сохранено в галерею «Волна»';
    }
    final bytes = await source.readAsBytes();
    final uri = await FilePicker.saveFile(
      fileName: name,
      bytes: bytes,
      mimeType: mime,
      dialogTitle: 'Сохранить файл',
    );
    if (uri == null) return null;
    return 'Файл сохранён';
  }

  static Future<String> _uniqueTarget(Directory dir, String name) async {
    final separator = Platform.pathSeparator;
    var candidate = '${dir.path}$separator$name';
    if (!await File(candidate).exists()) return candidate;
    final dot = name.lastIndexOf('.');
    final base = dot > 0 ? name.substring(0, dot) : name;
    final ext = dot > 0 ? name.substring(dot) : '';
    for (var index = 1; index < 1000; index++) {
      candidate = '${dir.path}$separator$base ($index)$ext';
      if (!await File(candidate).exists()) return candidate;
    }
    return candidate;
  }
}
