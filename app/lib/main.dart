// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import 'background/background_service.dart';
import 'rooms/room_screen.dart';
import 'ui/volna_theme.dart';
import 'ui/volna_widgets.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  volnaLiquidGlass = await BackgroundService.isLiquidGlassEnabled();
  SystemChrome.setSystemUIOverlayStyle(
    const SystemUiOverlayStyle(
      // Тёмный фон приложения: светлые часы и индикаторы на iOS/Android.
      statusBarBrightness: Brightness.dark,
      statusBarIconBrightness: Brightness.light,
      systemNavigationBarColor: Colors.transparent,
      systemNavigationBarIconBrightness: Brightness.light,
    ),
  );
  runApp(const VolnaApp());
}

class VolnaApp extends StatelessWidget {
  const VolnaApp({super.key});

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      title: 'Волна',
      debugShowCheckedModeBanner: false,
      theme: buildVolnaTheme(),
      home: const Scaffold(
        backgroundColor: Colors.transparent,
        body: VolnaBackdrop(child: ChatScreen()),
      ),
    );
  }
}
