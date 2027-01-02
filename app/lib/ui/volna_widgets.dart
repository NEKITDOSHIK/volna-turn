import 'dart:math' as math;
import 'dart:ui' as ui;

// ignore: deprecated_member_use
import 'package:flutter/material.dart';

import 'volna_theme.dart';

/// Фон приложения: глубокая синева с мягкими бирюзовым и фиолетовым свечением.
class VolnaBackdrop extends StatelessWidget {
  const VolnaBackdrop({super.key, required this.child});

  final Widget child;

  @override
  Widget build(BuildContext context) {
    return DecoratedBox(
      decoration: const BoxDecoration(
        gradient: LinearGradient(
          begin: Alignment.topLeft,
          end: Alignment.bottomRight,
          colors: [Color(0xFF0B1428), VolnaColors.bg, VolnaColors.bgDeep],
          stops: [0.0, 0.55, 1.0],
        ),
      ),
      child: LayoutBuilder(
        builder: (context, constraints) {
          final width = constraints.maxWidth;
          final height = constraints.maxHeight;
          return Stack(
            fit: StackFit.expand,
            children: [
              Positioned(
                top: -height * 0.38,
                right: -width * 0.12,
                width: math.max(560, width * 0.62),
                height: math.max(560, width * 0.62),
                child: IgnorePointer(
                  child: DecoratedBox(
                    decoration: BoxDecoration(
                      shape: BoxShape.circle,
                      gradient: RadialGradient(
                        colors: [
                          VolnaColors.aqua.withValues(alpha: 0.16),
                          VolnaColors.aqua.withValues(alpha: 0.04),
                          Colors.transparent,
                        ],
                        stops: const [0.0, 0.45, 1.0],
                      ),
                    ),
                  ),
                ),
              ),
              Positioned(
                bottom: -height * 0.45,
                left: -width * 0.16,
                width: math.max(600, width * 0.68),
                height: math.max(600, width * 0.68),
                child: IgnorePointer(
                  child: DecoratedBox(
                    decoration: BoxDecoration(
                      shape: BoxShape.circle,
                      gradient: RadialGradient(
                        colors: [
                          VolnaColors.violet.withValues(alpha: 0.15),
                          VolnaColors.violet.withValues(alpha: 0.03),
                          Colors.transparent,
                        ],
                        stops: const [0.0, 0.5, 1.0],
                      ),
                    ),
                  ),
                ),
              ),
              child,
            ],
          );
        },
      ),
    );
  }
}

/// Знак «Волны»: скруглённый квадрат с градиентом и две волны.
class VolnaMark extends StatelessWidget {
  const VolnaMark({super.key, this.size = 40});

  final double size;

  @override
  Widget build(BuildContext context) {
    return SizedBox(
      width: size,
      height: size,
      child: CustomPaint(painter: _VolnaMarkPainter()),
    );
  }
}

class _VolnaMarkPainter extends CustomPainter {
  @override
  void paint(Canvas canvas, Size size) {
    final rect = Offset.zero & size;
    final radius = Radius.circular(size.width * 0.3);
    final rrect = RRect.fromRectAndRadius(rect, radius);

    final fill = Paint()
      ..shader = const LinearGradient(
        begin: Alignment.topLeft,
        end: Alignment.bottomRight,
        colors: [VolnaColors.aquaBright, VolnaColors.aqua, VolnaColors.violet],
        stops: [0.0, 0.52, 1.0],
      ).createShader(rect);
    canvas.drawRRect(rrect, fill);

    canvas.save();
    canvas.clipRRect(rrect);

    // Блик в верхнем левом углу.
    final glow = Paint()
      ..shader = RadialGradient(
        colors: [Colors.white.withValues(alpha: 0.34), Colors.transparent],
      ).createShader(
        Rect.fromCircle(
          center: Offset(size.width * 0.24, size.height * 0.16),
          radius: size.width * 0.55,
        ),
      );
    canvas.drawRect(rect, glow);

    void wave(double y, double amplitude, double phase, double stroke,
        Color color) {
      final paint = Paint()
        ..style = PaintingStyle.stroke
        ..strokeCap = StrokeCap.round
        ..strokeWidth = stroke
        ..color = color;
      final path = Path();
      final steps = 40;
      final left = size.width * 0.17;
      final span = size.width * 0.66;
      for (var i = 0; i <= steps; i++) {
        final t = i / steps;
        final x = left + span * t;
        final waveY = y +
            math.sin(t * math.pi * 2.15 + phase) * amplitude * (0.6 + 0.4 * t);
        if (i == 0) {
          path.moveTo(x, waveY);
        } else {
          path.lineTo(x, waveY);
        }
      }
      canvas.drawPath(path, paint);
    }

    wave(size.height * 0.44, size.height * 0.075, 0.35, size.width * 0.085,
        const Color(0xFF06222A));
    wave(size.height * 0.63, size.height * 0.085, 1.15, size.width * 0.085,
        Colors.white.withValues(alpha: 0.92));

    canvas.restore();
  }

  @override
  bool shouldRepaint(covariant CustomPainter oldDelegate) => false;
}

/// «Жидкое стекло» для iOS: размытие фона, полупрозрачный градиент,
/// светлая грань и блик сверху.
class VolnaGlass extends StatelessWidget {
  const VolnaGlass({
    super.key,
    required this.child,
    this.padding = const EdgeInsets.all(16),
    this.radius = 24,
    this.tint,
    this.blur = 26,
    this.opacity = 1.0,
  });

  final Widget child;
  final EdgeInsetsGeometry padding;
  final double radius;
  final Color? tint;
  final double blur;
  final double opacity;

  @override
  Widget build(BuildContext context) {
    final r = BorderRadius.circular(radius);
    return Opacity(
      opacity: opacity,
      child: Container(
        decoration: BoxDecoration(
          borderRadius: r,
          boxShadow: [
            BoxShadow(
              color: Colors.black.withValues(alpha: 0.20),
              blurRadius: 30,
              spreadRadius: -4,
              offset: const Offset(0, 12),
            ),
          ],
        ),
        child: ClipRRect(
          borderRadius: r,
          child: BackdropFilter(
            filter: ui.ImageFilter.blur(sigmaX: blur, sigmaY: blur),
            child: Container(
              decoration: BoxDecoration(
                borderRadius: r,
                gradient: LinearGradient(
                  begin: Alignment.topLeft,
                  end: Alignment.bottomRight,
                  colors: [
                    Colors.white.withValues(alpha: 0.20),
                    (tint ?? VolnaColors.aqua).withValues(alpha: 0.09),
                    Colors.white.withValues(alpha: 0.06),
                  ],
                  stops: const [0.0, 0.48, 1.0],
                ),
                border: Border.all(
                  color: Colors.white.withValues(alpha: 0.26),
                  width: 1,
                ),
              ),
              child: Stack(
                children: [
                  Positioned.fill(
                    child: IgnorePointer(
                      child: DecoratedBox(
                        decoration: BoxDecoration(
                          gradient: LinearGradient(
                            begin: Alignment.topCenter,
                            end: Alignment.bottomCenter,
                            colors: [
                              Colors.white.withValues(alpha: 0.16),
                              Colors.transparent,
                            ],
                            stops: const [0.0, 0.38],
                          ),
                        ),
                      ),
                    ),
                  ),
                  Padding(padding: padding, child: child),
                ],
              ),
            ),
          ),
        ),
      ),
    );
  }
}

/// Стеклянная карточка с мягкой рамкой и лёгким градиентом.
class VolnaCard extends StatelessWidget {
  const VolnaCard({
    super.key,
    required this.child,
    this.padding = const EdgeInsets.all(16),
    this.radius = 18,
    this.tint,
  });

  final Widget child;
  final EdgeInsetsGeometry padding;
  final double radius;
  final Color? tint;

  @override
  Widget build(BuildContext context) {
    if (volnaLiquidGlass) {
      return VolnaGlass(
        padding: padding,
        radius: radius + 8,
        tint: tint,
        child: child,
      );
    }
    return Container(
      padding: padding,
      decoration: BoxDecoration(
        gradient: LinearGradient(
          begin: Alignment.topLeft,
          end: Alignment.bottomRight,
          colors: [
            (tint ?? VolnaColors.surface).withValues(alpha: 0.88),
            VolnaColors.surface.withValues(alpha: 0.7),
          ],
        ),
        borderRadius: BorderRadius.circular(radius),
        border: Border.all(color: VolnaColors.strokeSoft),
        boxShadow: [
          BoxShadow(
            color: Colors.black.withValues(alpha: 0.22),
            blurRadius: 22,
            offset: const Offset(0, 8),
          ),
        ],
      ),
      child: child,
    );
  }
}

/// Цветной статус-индикатор (фаза комнаты, E2EE, роли).
class VolnaPill extends StatelessWidget {
  const VolnaPill({
    super.key,
    required this.label,
    required this.color,
    this.icon,
    this.dot = false,
    this.tooltip,
  });

  final String label;
  final Color color;
  final IconData? icon;
  final bool dot;
  final String? tooltip;

  @override
  Widget build(BuildContext context) {
    final content = Container(
      padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 5),
      decoration: BoxDecoration(
        color: color.withValues(alpha: 0.13),
        borderRadius: BorderRadius.circular(30),
        border: Border.all(color: color.withValues(alpha: 0.34)),
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          if (dot)
            Container(
              width: 7,
              height: 7,
              decoration: BoxDecoration(color: color, shape: BoxShape.circle),
            )
          else if (icon != null)
            Icon(icon, size: 13, color: color),
          if (dot || icon != null) const SizedBox(width: 6),
          Text(
            label,
            style: TextStyle(
              fontSize: 12,
              fontWeight: FontWeight.w700,
              color: color,
              letterSpacing: 0.1,
            ),
          ),
        ],
      ),
    );
    final tip = tooltip;
    return tip == null ? content : Tooltip(message: tip, child: content);
  }
}

/// Основная кнопка с бирюзовым градиентом.
class VolnaPrimaryButton extends StatelessWidget {
  const VolnaPrimaryButton({
    super.key,
    required this.label,
    required this.onPressed,
    this.icon,
    this.loading = false,
    this.height = 48,
  });

  final String label;
  final VoidCallback? onPressed;
  final IconData? icon;
  final bool loading;
  final double height;

  @override
  Widget build(BuildContext context) {
    final enabled = onPressed != null && !loading;
    final radius = BorderRadius.circular(13);
    return Opacity(
      opacity: enabled ? 1 : 0.55,
      child: Material(
        color: Colors.transparent,
        borderRadius: radius,
        child: Ink(
          height: height,
          decoration: BoxDecoration(
            borderRadius: radius,
            gradient: enabled
                ? const LinearGradient(
                    begin: Alignment.topLeft,
                    end: Alignment.bottomRight,
                    colors: [VolnaColors.aquaBright, VolnaColors.aqua],
                  )
                : const LinearGradient(
                    colors: [VolnaColors.surfaceSoft, VolnaColors.surfaceHigh],
                  ),
            boxShadow: enabled
                ? [
                    BoxShadow(
                      color: VolnaColors.aqua.withValues(alpha: 0.28),
                      blurRadius: 20,
                      offset: const Offset(0, 6),
                    ),
                  ]
                : null,
          ),
          child: InkWell(
            borderRadius: radius,
            onTap: enabled ? onPressed : null,
            child: Center(
              child: Row(
                mainAxisSize: MainAxisSize.min,
                children: [
                  if (loading)
                    const SizedBox(
                      width: 17,
                      height: 17,
                      child: CircularProgressIndicator(
                        strokeWidth: 2.2,
                        color: Color(0xFF04141A),
                      ),
                    )
                  else if (icon != null)
                    Icon(icon, size: 18, color: const Color(0xFF04141A)),
                  if (loading || icon != null) const SizedBox(width: 9),
                  Text(
                    label,
                    style: const TextStyle(
                      fontSize: 14.5,
                      fontWeight: FontWeight.w800,
                      color: Color(0xFF04141A),
                      letterSpacing: 0.1,
                    ),
                  ),
                ],
              ),
            ),
          ),
        ),
      ),
    );
  }
}

/// Пункт списка «Как это работает».
class VolnaBullet extends StatelessWidget {
  const VolnaBullet(this.text, {super.key, this.accent = VolnaColors.aqua});

  final String text;
  final Color accent;

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.only(bottom: 9),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Padding(
            padding: const EdgeInsets.only(top: 6, right: 10),
            child: Container(
              width: 6,
              height: 6,
              decoration: BoxDecoration(
                color: accent,
                borderRadius: BorderRadius.circular(2),
              ),
            ),
          ),
          Expanded(
            child: Text(
              text,
              style: const TextStyle(
                color: VolnaColors.textMuted,
                fontSize: 12.5,
                height: 1.45,
              ),
            ),
          ),
        ],
      ),
    );
  }
}

/// Экранное уведомление (ошибка запуска, пустое состояние).
class VolnaNotice extends StatelessWidget {
  const VolnaNotice({
    super.key,
    required this.icon,
    required this.color,
    required this.title,
    required this.text,
    this.action,
  });

  final IconData icon;
  final Color color;
  final String title;
  final String text;
  final Widget? action;

  @override
  Widget build(BuildContext context) {
    return Center(
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 480),
        child: VolnaCard(
          padding: const EdgeInsets.all(26),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              Container(
                width: 62,
                height: 62,
                decoration: BoxDecoration(
                  shape: BoxShape.circle,
                  color: color.withValues(alpha: 0.12),
                  border: Border.all(color: color.withValues(alpha: 0.32)),
                ),
                child: Icon(icon, size: 30, color: color),
              ),
              const SizedBox(height: 16),
              Text(
                title,
                textAlign: TextAlign.center,
                style: const TextStyle(
                  fontSize: 19,
                  fontWeight: FontWeight.w800,
                  color: VolnaColors.text,
                ),
              ),
              const SizedBox(height: 8),
              Text(
                text,
                textAlign: TextAlign.center,
                style: const TextStyle(
                  color: VolnaColors.textMuted,
                  fontSize: 13.5,
                  height: 1.45,
                ),
              ),
              if (action != null) ...[const SizedBox(height: 18), action!],
            ],
          ),
        ),
      ),
    );
  }
}

/// Стабильный цвет аватара по идентификатору участника.
Color volnaAvatarColor(String seed) {
  const palette = [
    VolnaColors.aqua,
    VolnaColors.violet,
    VolnaColors.amber,
    VolnaColors.coral,
    Color(0xFF6FB6FF),
    Color(0xFF70D98B),
  ];
  var hash = 0;
  for (final code in seed.codeUnits) {
    hash = (hash * 31 + code) & 0x7fffffff;
  }
  return palette[hash % palette.length];
}
