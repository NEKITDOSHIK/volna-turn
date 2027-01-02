import 'dart:io' show Platform;

// ignore: deprecated_member_use
import 'package:flutter/material.dart';

/// Системный шрифт: на Windows это Segoe UI, на iOS — SF Pro.
final String volnaFontFamily = Platform.isIOS ? '.SF Pro Text' : 'Segoe UI';

/// «Жидкое стекло» включается на iOS, только если оно доступно и включено
/// в системе (iOS 26+ и не включено «Уменьшение прозрачности»).
/// Значение определяется при запуске через нативный мост.
bool volnaLiquidGlass = false;

/// Палитра «Волны»: глубокая синева, бирюзовый акцент и мягкий фиолетовый.
class VolnaColors {
  VolnaColors._();

  static const Color bg = Color(0xFF080E1C);
  static const Color bgDeep = Color(0xFF060A15);
  static const Color surface = Color(0xFF111A30);
  static const Color surfaceHigh = Color(0xFF182440);
  static const Color surfaceSoft = Color(0xFF1E2D4E);
  static const Color stroke = Color(0xFF283A60);
  static const Color strokeSoft = Color(0xFF1B2945);

  static const Color aqua = Color(0xFF3BD9C8);
  static const Color aquaBright = Color(0xFF7CF2E2);
  static const Color aquaDeep = Color(0xFF0E8F88);
  static const Color violet = Color(0xFF9F8FFF);
  static const Color amber = Color(0xFFF5BE66);
  static const Color coral = Color(0xFFFF7488);

  static const Color text = Color(0xFFF1F5FD);
  static const Color textMuted = Color(0xFFA3B0CE);
  static const Color textFaint = Color(0xFF6D7C9E);

  static const Color bubbleMine = Color(0xFF15424E);
  static const Color bubbleMineBorder = Color(0xFF2E7C84);
  static const Color bubbleOther = Color(0xFF192642);

  static const LinearGradient aquaGradient = LinearGradient(
    begin: Alignment.topLeft,
    end: Alignment.bottomRight,
    colors: [aquaBright, aqua],
  );

  static const LinearGradient brandGradient = LinearGradient(
    begin: Alignment.topLeft,
    end: Alignment.bottomRight,
    colors: [aqua, violet],
  );
}

ThemeData buildVolnaTheme() {
  final base = ThemeData(
    useMaterial3: true,
    brightness: Brightness.dark,
    fontFamily: volnaFontFamily,
    scaffoldBackgroundColor: VolnaColors.bg,
    colorScheme: const ColorScheme.dark(
      primary: VolnaColors.aqua,
      onPrimary: Color(0xFF04141A),
      secondary: VolnaColors.violet,
      onSecondary: Color(0xFF100C24),
      error: VolnaColors.coral,
      onError: Color(0xFF1C0509),
      surface: VolnaColors.surface,
      onSurface: VolnaColors.text,
      outline: VolnaColors.stroke,
    ),
  );

  final rounded = RoundedRectangleBorder(
    borderRadius: BorderRadius.circular(volnaLiquidGlass ? 22 : 14),
  );

  return base.copyWith(
    textTheme: base.textTheme.apply(
      bodyColor: VolnaColors.text,
      displayColor: VolnaColors.text,
      fontFamily: volnaFontFamily,
    ),
    dividerTheme: const DividerThemeData(
      color: VolnaColors.strokeSoft,
      thickness: 1,
      space: 1,
    ),
    tooltipTheme: TooltipThemeData(
      decoration: BoxDecoration(
        color: VolnaColors.surfaceSoft,
        borderRadius: BorderRadius.circular(10),
        border: Border.all(color: VolnaColors.stroke),
      ),
      textStyle: const TextStyle(
        color: VolnaColors.text,
        fontSize: 12,
        height: 1.35,
      ),
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 9),
    ),
    filledButtonTheme: FilledButtonThemeData(
      style: FilledButton.styleFrom(
        backgroundColor: VolnaColors.aqua,
        foregroundColor: const Color(0xFF04141A),
        disabledBackgroundColor: VolnaColors.surfaceSoft,
        disabledForegroundColor: VolnaColors.textFaint,
        textStyle: const TextStyle(fontSize: 14, fontWeight: FontWeight.w700),
        padding: const EdgeInsets.symmetric(horizontal: 18, vertical: 15),
        shape: rounded,
      ),
    ),
    outlinedButtonTheme: OutlinedButtonThemeData(
      style: OutlinedButton.styleFrom(
        foregroundColor: VolnaColors.text,
        side: const BorderSide(color: VolnaColors.stroke),
        textStyle: const TextStyle(fontSize: 13.5, fontWeight: FontWeight.w600),
        padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 13),
        shape: rounded,
      ),
    ),
    textButtonTheme: TextButtonThemeData(
      style: TextButton.styleFrom(
        foregroundColor: VolnaColors.aqua,
        textStyle: const TextStyle(fontSize: 13.5, fontWeight: FontWeight.w600),
        shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(10)),
      ),
    ),
    iconButtonTheme: IconButtonThemeData(
      style: IconButton.styleFrom(foregroundColor: VolnaColors.textMuted),
    ),
    dialogTheme: DialogThemeData(
      backgroundColor: volnaLiquidGlass
          ? VolnaColors.surface.withValues(alpha: 0.82)
          : VolnaColors.surface,
      surfaceTintColor: Colors.transparent,
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.circular(volnaLiquidGlass ? 30 : 22),
        side: BorderSide(
          color: volnaLiquidGlass
              ? Colors.white.withValues(alpha: 0.22)
              : VolnaColors.stroke,
        ),
      ),
      titleTextStyle: TextStyle(
        fontFamily: volnaFontFamily,
        fontSize: 19,
        fontWeight: FontWeight.w700,
        color: VolnaColors.text,
      ),
      contentTextStyle: TextStyle(
        fontFamily: volnaFontFamily,
        fontSize: 14,
        height: 1.45,
        color: VolnaColors.textMuted,
      ),
    ),
    snackBarTheme: SnackBarThemeData(
      behavior: SnackBarBehavior.floating,
      backgroundColor: volnaLiquidGlass
          ? VolnaColors.surfaceHigh.withValues(alpha: 0.86)
          : VolnaColors.surfaceSoft,
      contentTextStyle: TextStyle(
        fontFamily: volnaFontFamily,
        color: VolnaColors.text,
        fontSize: 13.5,
      ),
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.circular(volnaLiquidGlass ? 22 : 14),
        side: BorderSide(
          color: volnaLiquidGlass
              ? Colors.white.withValues(alpha: 0.2)
              : VolnaColors.stroke,
        ),
      ),
      width: 460,
    ),
    inputDecorationTheme: InputDecorationTheme(
      filled: true,
      fillColor: volnaLiquidGlass
          ? VolnaColors.surfaceHigh.withValues(alpha: 0.5)
          : VolnaColors.surfaceHigh,
      labelStyle: const TextStyle(color: VolnaColors.textMuted, fontSize: 13.5),
      floatingLabelStyle: const TextStyle(
        color: VolnaColors.aqua,
        fontSize: 13.5,
        fontWeight: FontWeight.w600,
      ),
      hintStyle: const TextStyle(color: VolnaColors.textFaint, fontSize: 13.5),
      helperStyle: const TextStyle(
        color: VolnaColors.textFaint,
        fontSize: 11.5,
        height: 1.35,
      ),
      helperMaxLines: 3,
      errorStyle: const TextStyle(color: VolnaColors.coral, fontSize: 11.5),
      contentPadding: const EdgeInsets.symmetric(horizontal: 14, vertical: 14),
      border: OutlineInputBorder(
        borderRadius: BorderRadius.circular(13),
        borderSide: const BorderSide(color: VolnaColors.strokeSoft),
      ),
      enabledBorder: OutlineInputBorder(
        borderRadius: BorderRadius.circular(13),
        borderSide: const BorderSide(color: VolnaColors.strokeSoft),
      ),
      focusedBorder: OutlineInputBorder(
        borderRadius: BorderRadius.circular(13),
        borderSide: const BorderSide(color: VolnaColors.aqua, width: 1.4),
      ),
      disabledBorder: OutlineInputBorder(
        borderRadius: BorderRadius.circular(13),
        borderSide: const BorderSide(color: VolnaColors.strokeSoft),
      ),
    ),
    progressIndicatorTheme: const ProgressIndicatorThemeData(
      color: VolnaColors.aqua,
      linearTrackColor: VolnaColors.surfaceSoft,
      circularTrackColor: Colors.transparent,
    ),
    textSelectionTheme: TextSelectionThemeData(
      cursorColor: VolnaColors.aqua,
      selectionColor: VolnaColors.aqua.withValues(alpha: 0.28),
      selectionHandleColor: VolnaColors.aqua,
    ),
    scrollbarTheme: ScrollbarThemeData(
      thickness: WidgetStateProperty.resolveWith(
        (states) => states.contains(WidgetState.hovered) ? 7 : 5,
      ),
      radius: const Radius.circular(8),
      thumbColor: WidgetStateProperty.resolveWith(
        (states) => states.contains(WidgetState.hovered)
            ? VolnaColors.aqua.withValues(alpha: 0.55)
            : VolnaColors.textFaint.withValues(alpha: 0.45),
      ),
    ),
  );
}
