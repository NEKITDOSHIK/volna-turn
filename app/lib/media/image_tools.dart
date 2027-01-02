import 'dart:typed_data';

import 'package:image/image.dart' as img;

/// Сжимает изображение: уменьшает до [maxSide] по большей стороне и
/// перекодирует в JPEG заданного качества. Запускается в отдельном изоляте.
Uint8List? compressImage(
  Uint8List input, {
  int maxSide = 2048,
  int quality = 82,
}) {
  final decoded = img.decodeImage(input);
  if (decoded == null) return null;
  var image = decoded;
  if (image.width > maxSide || image.height > maxSide) {
    if (image.width >= image.height) {
      image = img.copyResize(
        image,
        width: maxSide,
        interpolation: img.Interpolation.average,
      );
    } else {
      image = img.copyResize(
        image,
        height: maxSide,
        interpolation: img.Interpolation.average,
      );
    }
  }
  if (image.numChannels == 4) {
    final background = img.Image(
      width: image.width,
      height: image.height,
      numChannels: 3,
    );
    img.fill(background, color: img.ColorRgb8(255, 255, 255));
    img.compositeImage(background, image);
    image = background;
  }
  final encoded = img.encodeJpg(image, quality: quality);
  return Uint8List.fromList(encoded);
}

Uint8List? compressPhotoBytes(Uint8List input) =>
    compressImage(input, maxSide: 1600, quality: 80);

Uint8List? compressAvatarBytes(Uint8List input) =>
    compressImage(input, maxSide: 128, quality: 74);
