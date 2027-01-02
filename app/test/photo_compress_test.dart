import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:image/image.dart' as img;

import 'package:volna/media/image_tools.dart';

void main() {
  test('compressPhotoBytes resizes large photos and encodes JPEG', () {
    final source = img.Image(width: 2600, height: 1300, numChannels: 3);
    img.fill(source, color: img.ColorRgb8(40, 120, 190));
    final input = Uint8List.fromList(img.encodeJpg(source, quality: 95));

    final compressed = compressPhotoBytes(input);
    expect(compressed, isNotNull);
    expect(compressed!.isNotEmpty, isTrue);
    final decoded = img.decodeImage(compressed);
    expect(decoded, isNotNull);
    expect(decoded!.width, 1600);
    expect(decoded.height, lessThanOrEqualTo(1600));
    expect(decoded.width, lessThan(2600));
  });
}
