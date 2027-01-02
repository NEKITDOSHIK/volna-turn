import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:isolate';
import 'dart:math';

import 'package:audioplayers/audioplayers.dart';
import 'package:file_picker/file_picker.dart';
// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_webrtc/flutter_webrtc.dart';
import 'package:mobile_scanner/mobile_scanner.dart';
import 'package:open_filex/open_filex.dart';
import 'package:qr_flutter/qr_flutter.dart';
import 'package:record/record.dart';

import '../background/background_service.dart';
import '../bridge/rust_bridge.dart';
import '../calls/group_call.dart';
import '../calls/voice_call.dart';
import '../media/image_tools.dart';
import '../media/media_tools.dart';
import '../profile/profile_store.dart';
import '../src/rust/api/chat.dart';
import '../ui/volna_theme.dart';
import '../ui/volna_widgets.dart';
import '../vk/vk_auth.dart';

/// Внутренний префикс пароля для ядра: помечает личный чат, чтобы повторный
/// вход не требовал подтверждения и работал даже без собеседника онлайн.
/// В ProfileStore и приглашениях пароль хранится без префикса.
const String _personalPasswordMarker = '\u0001volna:personal:';

/// «Волна»: комнаты поверх VK-звонка.
///
/// Экран совмещает лобби (создание и вход в комнату, сохранённые истории)
/// и активную сессию (заявки владельцу, участники, сообщения).
class ChatScreen extends StatefulWidget {
  const ChatScreen({super.key});

  @override
  State<ChatScreen> createState() => _ChatScreenState();
}

class _ChatScreenState extends State<ChatScreen> with WidgetsBindingObserver {
  final ScrollController _scroll = ScrollController();
  final TextEditingController _messageInput = TextEditingController();
  final FocusNode _inputFocus = FocusNode();
  final TextEditingController _profileNicknameCtrl = TextEditingController();
  final TextEditingController _profileBioCtrl = TextEditingController();
  final TextEditingController _chatSearchCtrl = TextEditingController();

  Timer? _pollTimer;
  bool _rustReady = false;
  bool _rustFailed = false;
  String _bootError = '';
  bool _polling = false;
  bool _busy = false;
  bool _sending = false;
  bool _vkBusy = false;
  bool _vkLoggedIn = false;
  bool _useVkLogin = false;
  bool _autoApprove = true;
  final Set<String> _autoApproving = <String>{};
  bool _sendingAttachment = false;
  final AudioRecorder _recorder = AudioRecorder();
  bool _recording = false;
  Timer? _recordTimer;
  Duration _recordElapsed = Duration.zero;
  String _voiceMime = 'audio/mp4';
  String _voiceExt = 'm4a';
  int _navTab = 0;
  int _compactTab = 0;
  int _revision = 0;
  _Snapshot? _snapshot;
  List<_SavedRoom> _savedRooms = const <_SavedRoom>[];
  bool _savedLoading = true;
  String _scrollKey = '';
  bool _minimized = false;
  String _roomPassword = '';
  _ChatMessage? _replyingTo;
  Timer? _typingTimer;
  bool _typingSent = false;
  DateTime _lastTypingSent = DateTime.fromMillisecondsSinceEpoch(0);
  int _lastReadIncoming = 0;
  // Локальный профиль и личные чаты.
  String _profileNickname = '';
  String _profileAvatar = '';
  String _profileBio = '';
  int _savedTab = 0;
  String _pendingPersonalMode = '';
  String _pendingPersonalPassword = '';
  String _pendingPersonalTitle = '';
  bool _pendingPersonalInvite = false;
  bool _autoEnterTried = false;
  final Set<String> _seenIncomingIds = <String>{};
  String _notifyRoomId = '';
  String _profileSyncedRoomId = '';
  String _profileSyncedSig = '';
  bool _appResumed = true;
  late final VoiceCallController _callController;
  late final GroupCallController _groupCall;
  String _callSignalRoomId = '';
  int _lastCallSignalId = 0;
  final Map<String, int> _unread = <String, int>{};
  String? _highlightMessageId;
  Timer? _highlightTimer;
  _PendingForward? _pendingForward;
  String? _mergingPersonalRoomId;

  @override
  void initState() {
    super.initState();
    _callController = VoiceCallController(
      onSendSignal: _sendCallSignal,
      onStateChanged: () {
        if (mounted) setState(() {});
      },
      onEnded: (message) {
        if (mounted && message != null && message.isNotEmpty) {
          _showMessage(message);
        }
      },
    );
    _groupCall = GroupCallController(
      selfId: '',
      selfName: '',
      onSendSignal: _sendCallSignal,
      onStateChanged: () {
        if (mounted) setState(() {});
      },
      onEnded: (message) {
        if (mounted && message != null && message.isNotEmpty) {
          _showMessage(message);
        }
      },
    );
    WidgetsBinding.instance.addObserver(this);
    unawaited(_boot());
  }

  Future<void> _sendCallSignal(String toId, String data) async {
    try {
      await chatRoomAction(
        action: 'call_signal',
        target: jsonEncode({'to': toId, 'data': data}),
        flag: false,
      );
    } catch (_) {}
  }

  void _processCallSignals(_Snapshot snap) {
    if (snap.roomId != _callSignalRoomId) {
      _callSignalRoomId = snap.roomId ?? '';
      _lastCallSignalId = 0;
      if (_callController.inCall) {
        unawaited(_callController.forceEnd());
      }
      if (_groupCall.inCall) {
        unawaited(_groupCall.forceEnd());
      }
    }
    _callController.configureIce(
      username: snap.turnUsername,
      password: snap.turnPassword,
      servers: snap.turnServers,
    );
    _groupCall.configureIce(
      username: snap.turnUsername,
      password: snap.turnPassword,
      servers: snap.turnServers,
    );
    _groupCall.updateSelf(snap.memberId ?? '', snap.nickname ?? '');
    if (snap.phase != 'connected') {
      if (_callController.inCall) {
        unawaited(_callController.forceEnd('Соединение потеряно'));
      }
      if (_groupCall.inCall) {
        unawaited(_groupCall.forceEnd('Соединение потеряно'));
      }
      return;
    }
    final personal = _isPersonalRoom(snap.roomId);
    for (final signal in snap.callSignals) {
      if (signal.id <= _lastCallSignalId) continue;
      _lastCallSignalId = signal.id;
      try {
        final decoded = jsonDecode(signal.data);
        if (decoded is! Map<String, dynamic>) continue;
        final isGroup =
            decoded['group'] == true || decoded['callId'] != null;
        if (isGroup) {
          unawaited(_groupCall.handleSignal(signal.fromId, decoded));
        } else if (personal) {
          unawaited(_callController.handleSignal(signal.fromId, decoded));
        }
      } catch (_) {}
    }
  }

  Future<void> _startGroupCall() async {
    final snap = _snapshot;
    if (snap == null || snap.phase != 'connected') return;
    if (_callController.inCall || _groupCall.inCall) return;
    _groupCall.configureIce(
      username: snap.turnUsername,
      password: snap.turnPassword,
      servers: snap.turnServers,
    );
    _groupCall.updateSelf(snap.memberId ?? '', snap.nickname ?? '');
    await _groupCall.startCall();
  }

  Future<void> _startVoiceCall(_Member other, {bool video = false}) async {
    final snap = _snapshot;
    if (snap == null || snap.phase != 'connected' || _callController.inCall) {
      return;
    }
    if (!other.online) {
      _showMessage('Собеседник не в сети');
      return;
    }
    _callController.configureIce(
      username: snap.turnUsername,
      password: snap.turnPassword,
      servers: snap.turnServers,
    );
    await _callController.startCall(other.id, other.nickname, video: video);
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    _appResumed = state == AppLifecycleState.resumed;
    if (_appResumed) {
      unawaited(
        _poll().then((_) {
          if (mounted && _snapshot != null) _maybeMarkRead(_snapshot!);
        }),
      );
    } else if (state == AppLifecycleState.paused &&
        ProfileStore.backgroundEnabled) {
      // Попросить у iOS короткое окно фоновой работы, а на Android
      // убедиться, что foreground-service запущен.
      unawaited(BackgroundService.startBackground());
    }
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    unawaited(_callController.forceEnd());
    unawaited(_groupCall.forceEnd());
    _pollTimer?.cancel();
    _recordTimer?.cancel();
    _typingTimer?.cancel();
    unawaited(_recorder.dispose());
    _scroll.dispose();
    _inputFocus.dispose();
    _messageInput.dispose();
    _profileNicknameCtrl.dispose();
    _profileBioCtrl.dispose();
    _chatSearchCtrl.dispose();
    _highlightTimer?.cancel();
    super.dispose();
  }

  Future<void> _boot() async {
    await RustBridge.ensureReady();
    await ProfileStore.load();
    if (mounted) {
      setState(() {
        _profileNickname = ProfileStore.profile.nickname;
        _profileAvatar = ProfileStore.profile.avatar;
        _profileBio = ProfileStore.profile.bio;
        _profileNicknameCtrl.text = _profileNickname;
        _profileBioCtrl.text = _profileBio;
      });
    }
    if (!mounted) return;
    try {
      await chatPoll(sinceRevision: BigInt.zero);
    } catch (error) {
      final text = _cleanError(error);
      if (mounted) {
        setState(() {
          _rustFailed = true;
          _bootError = text;
          _savedLoading = false;
        });
      }
      return;
    }
    if (!mounted) return;
    setState(() {
      _rustReady = true;
      _rustFailed = false;
      _bootError = '';
    });
    await _refreshVkStatus();
    await _refreshSavedRooms();
    await _tryAutoEnterPersonal();
    await _poll();
    if (!mounted) return;
    _pollTimer?.cancel();
    _pollTimer = Timer.periodic(
      const Duration(milliseconds: 300),
      (_) => unawaited(_poll()),
    );
    if (!ProfileStore.backgroundPromptShown) {
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (mounted) unawaited(_showBackgroundRationale());
      });
    } else if (ProfileStore.backgroundEnabled) {
      unawaited(_activateBackground(requestPermission: false));
    }
  }

  Future<void> _showBackgroundRationale() async {
    if (!mounted || ProfileStore.backgroundPromptShown) return;
    final allow = await showDialog<bool>(
      context: context,
      barrierDismissible: false,
      builder: (ctx) => AlertDialog(
        title: const Text('Уведомления и работа в фоне'),
        content: const SingleChildScrollView(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                'Чтобы сообщения от друзей приходили, даже когда чат свёрнут '
                'или экран выключен, «Волне» нужно работать в фоне и показывать '
                'уведомления.',
                style: TextStyle(fontSize: 13.5, height: 1.4),
              ),
              SizedBox(height: 10),
              Text(
                '• На Android приложение работает в фоне с постоянным '
                'уведомлением-индикатором и держит подключение личного чата.\n'
                '• Понадобится разрешение на уведомления — без него система '
                'не покажет новые сообщения.\n'
                '• На iPhone фон ограничен системой: приложение остаётся на '
                'связи, пока запущено или некоторое время после сворачивания; '
                'уведомления тоже потребуют разрешения.\n'
                '• Отключить фоновую работу и уведомления можно в настройках.',
                style: TextStyle(
                  fontSize: 12.5,
                  height: 1.45,
                  color: VolnaColors.textMuted,
                ),
              ),
            ],
          ),
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx, false),
            child: const Text('Не сейчас'),
          ),
          FilledButton.icon(
            onPressed: () => Navigator.pop(ctx, true),
            icon: const Icon(Icons.notifications_active_rounded, size: 18),
            label: const Text('Разрешить'),
          ),
        ],
      ),
    );
    await ProfileStore.setBackgroundSettings(
      enabled: allow == true,
      promptShown: true,
    );
    if (allow == true && mounted) {
      await _activateBackground(requestPermission: true);
    }
  }

  Future<void> _activateBackground({required bool requestPermission}) async {
    if (!ProfileStore.backgroundEnabled) {
      await BackgroundService.stopBackground();
      return;
    }
    var granted = await BackgroundService.isNotificationPermissionGranted();
    if (!granted && requestPermission) {
      granted = await BackgroundService.requestNotificationPermission();
    }
    // На Windows и Android/iOS без системного запрета уведомления показываются
    // локально; на Windows отдельного разрешения нет.
    if (Platform.isWindows) granted = true;
    if (!granted) {
      if (requestPermission && mounted) {
        _showMessage(
          'Уведомления не разрешены. Включите их в настройках системы, '
          'чтобы получать сообщения в фоне.',
        );
      }
      return;
    }
    final persistent = await BackgroundService.startBackground();
    if (!persistent && Platform.isIOS && requestPermission && mounted) {
      _showMessage(
        'На iOS приложение работает в фоне ограниченно; уведомления будут '
        'приходить, пока приложение запущено.',
      );
    }
  }

  void _retryBoot() {
    setState(() {
      _rustFailed = false;
      _bootError = '';
      _savedLoading = true;
    });
    unawaited(_boot());
  }

  // -------------------------------------------------------------------------
  // Опрос ядра
  // -------------------------------------------------------------------------

  Future<void> _poll() async {
    if (!_rustReady || _polling) return;
    _polling = true;
    try {
      final raw = await chatPoll(sinceRevision: BigInt.from(_revision));
      if (!mounted || raw.contains('"unchanged":true')) return;
      final map = jsonDecode(raw) as Map<String, dynamic>;
      final snap = _Snapshot.fromJson(map);
      final wasPhase = _snapshot?.phase ?? 'idle';
      final wasIdle = wasPhase == 'idle';
      final nowIdle = snap.phase == 'idle';
      setState(() {
        _revision = snap.revision;
        _snapshot = snap;
        if (nowIdle) _compactTab = 0;
        if (nowIdle || snap.phase == 'failed') _minimized = false;
        if (nowIdle) {
          _roomPassword = '';
          _replyingTo = null;
          _profileSyncedRoomId = '';
          _profileSyncedSig = '';
          _notifyRoomId = '';
        }
        if (_replyingTo != null &&
            !snap.messages.any((message) => message.id == _replyingTo!.id)) {
          _replyingTo = null;
        }
      });
      if (nowIdle) _scrollKey = '';
      if (wasIdle != nowIdle || wasPhase != snap.phase) {
        unawaited(_refreshSavedRooms());
      }
      unawaited(_finalizePendingPersonal(snap));
      unawaited(_syncPersonalMeta(snap));
      unawaited(_syncProfileIfNeeded(snap));
      unawaited(_processPendingForward(snap));
      _processCallSignals(snap);
      _notifyIncoming(snap);
      _maybeAutoApprove(snap);
      _maybeScroll(snap);
      _maybeMarkRead(snap);
    } catch (_) {
      // Временная ошибка опроса: следующий тик повторит попытку.
    } finally {
      _polling = false;
    }
  }

  /// В режиме «Впускать автоматически» владелец подтверждает новые заявки
  /// сам, не дожидаясь нажатия кнопки. По умолчанию включено.
  void _maybeAutoApprove(_Snapshot snap) {
    if (!_autoApprove || snap.phase != 'connected' || !snap.canApprove) {
      _autoApproving.clear();
      return;
    }
    final pendingIds = snap.pending.map((request) => request.instanceId).toSet();
    _autoApproving.removeWhere((id) => !pendingIds.contains(id));
    for (final request in snap.pending) {
      if (!_autoApproving.add(request.instanceId)) continue;
      unawaited(_autoApproveRequest(request.instanceId));
    }
  }

  Future<void> _autoApproveRequest(String instanceId) async {
    try {
      await chatApprove(instanceId: instanceId);
    } catch (_) {
      // Заявка могла устареть — следующий снимок состояния всё поправит.
      _autoApproving.remove(instanceId);
    }
  }

  void _maybeMarkRead(_Snapshot snap) {
    if (snap.phase != 'connected') {
      _lastReadIncoming = 0;
      return;
    }
    if (_navTab != 0 || _minimized || !_appResumed) return;
    final roomId = snap.roomId;
    if (roomId != null && (_unread[roomId] ?? 0) != 0) {
      _unread[roomId] = 0;
      if (mounted) setState(() {});
    }
    final incoming = snap.messages.where((message) => !message.mine).length;
    if (incoming == 0) {
      _lastReadIncoming = 0;
      return;
    }
    if (incoming != _lastReadIncoming) {
      _lastReadIncoming = incoming;
      unawaited(_silentAction('mark_read', '', false));
    }
  }

  Future<void> _silentAction(String action, String target, bool flag) async {
    try {
      await chatRoomAction(action: action, target: target, flag: flag);
    } catch (_) {}
  }

  String _formatSize(int bytes) {
    if (bytes >= 1024 * 1024) {
      return '${(bytes / (1024 * 1024)).toStringAsFixed(1)} МБ';
    }
    if (bytes >= 1024) return '${(bytes / 1024).round()} КБ';
    return '$bytes Б';
  }

  Future<void> _showMessageMenu(
    _ChatMessage message,
    _Snapshot snap,
    bool canModerate,
  ) async {
    if (!mounted) return;
    final canReply = message.id.isNotEmpty;
    final canCopy = message.text.trim().isNotEmpty;
    final canEdit = message.mine &&
        message.id.isNotEmpty &&
        message.attachment == null &&
        message.text.trim().isNotEmpty;
    final canDelete = message.mine || canModerate;
    final canPin = message.id.isNotEmpty &&
        (snap.members.length <= 2 || canModerate);
    final isPinned = snap.pinnedIds.contains(message.id);
    final canForward =
        (message.text.trim().isNotEmpty || message.attachment != null) &&
        _savedRooms.any((room) => room.roomId != snap.roomId);
    final sender = message.mine
        ? 'Вы'
        : (message.nickname.isEmpty ? 'Участник' : message.nickname);
    final choice = await showModalBottomSheet<String>(
      context: context,
      backgroundColor: VolnaColors.surface,
      shape: const RoundedRectangleBorder(
        borderRadius: BorderRadius.vertical(top: Radius.circular(22)),
      ),
      builder: (ctx) => SafeArea(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            const SizedBox(height: 10),
            Container(
              width: 38,
              height: 4,
              decoration: BoxDecoration(
                color: VolnaColors.strokeSoft,
                borderRadius: BorderRadius.circular(2),
              ),
            ),
            Padding(
              padding: const EdgeInsets.fromLTRB(18, 12, 18, 6),
              child: Row(
                children: [
                  Expanded(
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        Text(
                          sender,
                          style: const TextStyle(
                            color: VolnaColors.aqua,
                            fontSize: 12.5,
                            fontWeight: FontWeight.w700,
                          ),
                        ),
                        const SizedBox(height: 2),
                        Text(
                          _messagePreview(message),
                          maxLines: 2,
                          overflow: TextOverflow.ellipsis,
                          style: const TextStyle(
                            color: VolnaColors.textMuted,
                            fontSize: 12.5,
                          ),
                        ),
                      ],
                    ),
                  ),
                ],
              ),
            ),
            const Divider(height: 1, color: VolnaColors.strokeSoft),
            if (canReply)
              ListTile(
                leading: const Icon(Icons.reply_rounded, color: VolnaColors.aqua),
                title: const Text('Ответить'),
                onTap: () => Navigator.pop(ctx, 'reply'),
              ),
            if (canCopy)
              ListTile(
                leading: const Icon(
                  Icons.copy_rounded,
                  color: VolnaColors.textMuted,
                ),
                title: const Text('Копировать текст'),
                onTap: () => Navigator.pop(ctx, 'copy'),
              ),
            if (canEdit)
              ListTile(
                leading: const Icon(
                  Icons.edit_rounded,
                  color: VolnaColors.aqua,
                ),
                title: const Text('Изменить'),
                onTap: () => Navigator.pop(ctx, 'edit'),
              ),
            if (canForward)
              ListTile(
                leading: const Icon(
                  Icons.forward_rounded,
                  color: VolnaColors.aqua,
                ),
                title: const Text('Переслать'),
                onTap: () => Navigator.pop(ctx, 'forward'),
              ),
            if (canPin)
              ListTile(
                leading: Icon(
                  isPinned
                      ? Icons.push_pin_outlined
                      : Icons.push_pin_rounded,
                  color: VolnaColors.amber,
                ),
                title: Text(isPinned ? 'Открепить' : 'Закрепить'),
                onTap: () => Navigator.pop(ctx, 'pin'),
              ),
            if (canDelete)
              ListTile(
                leading: const Icon(
                  Icons.delete_outline_rounded,
                  color: VolnaColors.coral,
                ),
                title: const Text(
                  'Удалить',
                  style: TextStyle(color: VolnaColors.coral),
                ),
                onTap: () => Navigator.pop(ctx, 'delete'),
              ),
            const SizedBox(height: 6),
          ],
        ),
      ),
    );
    if (!mounted || choice == null) return;
    if (choice == 'reply') {
      _startReply(message);
    } else if (choice == 'copy') {
      if (canCopy) {
        await Clipboard.setData(ClipboardData(text: message.text));
        if (mounted) _showMessage('Текст скопирован');
      }
    } else if (choice == 'edit') {
      await _editMessage(message);
    } else if (choice == 'forward') {
      await _forwardMessage(snap, message);
    } else if (choice == 'pin') {
      await _roomAction('pin_message', message.id, false);
      await _poll();
    } else if (choice == 'delete') {
      await _confirmDeleteMessage(message);
    }
  }

  Future<void> _forwardMessage(_Snapshot snap, _ChatMessage message) async {
    final targets = _savedRooms
        .where((room) => room.roomId != snap.roomId)
        .toList();
    if (targets.isEmpty) {
      _showMessage('Нет других сохранённых чатов для пересылки');
      return;
    }
    final targetId = await showModalBottomSheet<String>(
      context: context,
      backgroundColor: VolnaColors.surface,
      shape: const RoundedRectangleBorder(
        borderRadius: BorderRadius.vertical(top: Radius.circular(22)),
      ),
      builder: (ctx) => SafeArea(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            const Padding(
              padding: EdgeInsets.fromLTRB(18, 16, 18, 8),
              child: Text(
                'Переслать в чат',
                style: TextStyle(
                  fontSize: 16,
                  fontWeight: FontWeight.w800,
                  color: VolnaColors.text,
                ),
              ),
            ),
            Flexible(
              child: ListView(
                shrinkWrap: true,
                children: [
                  for (final room in targets)
                    ListTile(
                      leading: _AvatarView(
                        avatar:
                            ProfileStore.personal[room.roomId]?.avatar ?? '',
                        initial: _savedRoomTitle(room)
                            .substring(0, 1)
                            .toUpperCase(),
                        color: ProfileStore.personal.containsKey(room.roomId)
                            ? VolnaColors.aqua
                            : VolnaColors.violet,
                        size: 36,
                      ),
                      title: Text(_savedRoomTitle(room)),
                      subtitle: Text(
                        ProfileStore.personal.containsKey(room.roomId)
                            ? 'Личный чат'
                            : 'Группа',
                        style: const TextStyle(fontSize: 11.5),
                      ),
                      onTap: () => Navigator.pop(ctx, room.roomId),
                    ),
                ],
              ),
            ),
            const SizedBox(height: 8),
          ],
        ),
      ),
    );
    if (targetId == null || !mounted) return;
    _SavedRoom? target;
    for (final room in targets) {
      if (room.roomId == targetId) {
        target = room;
        break;
      }
    }
    if (target == null) return;
    final title = _savedRoomTitle(target);
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Переслать сообщение?'),
        content: Text(
          'Сообщение будет отправлено в «$title». Текущее подключение '
          'закроется, а откроется целевой чат.',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx, false),
            child: const Text('Отмена'),
          ),
          FilledButton(
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('Переслать'),
          ),
        ],
      ),
    );
    if (confirmed != true || !mounted) return;
    Uint8List? bytes;
    final att = message.attachment;
    if (att != null &&
        !att.cancelled &&
        att.complete &&
        att.path != null &&
        att.path!.isNotEmpty) {
      try {
        final file = File(att.path!);
        if (await file.exists()) bytes = await file.readAsBytes();
      } catch (_) {}
    }
    final fromNick = message.mine
        ? (_profileNickname.trim().isNotEmpty
            ? _profileNickname.trim()
            : (_snapshot?.nickname ?? ''))
        : message.nickname;
    _pendingForward = _PendingForward(
      roomId: target.roomId,
      fromNick: fromNick,
      text: message.text,
      bytes: bytes,
      kind: att?.kind,
      name: att?.name,
      mime: att?.mime,
      durationMs: att?.durationMs ?? 0,
    );
    _navTab = 0;
    _minimized = false;
    if (ProfileStore.personal.containsKey(target.roomId)) {
      final password = await ProfileStore.personalPassword(target.roomId);
      if (password == null || password.isEmpty) {
        _pendingForward = null;
        _showMessage('Не удалось открыть сохранённый пароль чата');
        return;
      }
      await _enterPersonalRoom(target, password);
    } else {
      await _disconnectForSwitch();
      if (!mounted) return;
      await _openSavedRoom(target);
      if (_snapshot?.phase == 'idle' || _snapshot?.roomId != target.roomId) {
        _pendingForward = null;
      }
    }
  }

  String _savedRoomTitle(_SavedRoom room) {
    final meta = ProfileStore.personal[room.roomId];
    if (meta != null && meta.title.trim().isNotEmpty) return meta.title.trim();
    return room.nickname.trim().isEmpty ? 'Чат' : room.nickname.trim();
  }

  void _jumpToMessage(_Snapshot snap, String id) {
    final index = snap.messages.indexWhere((message) => message.id == id);
    if (index < 0) {
      _showMessage('Сообщение не найдено');
      return;
    }
    _highlightTimer?.cancel();
    setState(() => _highlightMessageId = id);
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted || !_scroll.hasClients) return;
      final fromBottom = snap.messages.length - 1 - index;
      final max = _scroll.position.maxScrollExtent;
      final target = (fromBottom * 86.0).clamp(0.0, max);
      _scroll.animateTo(
        target,
        duration: const Duration(milliseconds: 320),
        curve: Curves.easeOutCubic,
      );
    });
    _highlightTimer = Timer(const Duration(seconds: 2), () {
      if (mounted) setState(() => _highlightMessageId = null);
    });
  }

  Future<void> _showChatSearch(_Snapshot snap) async {
    final controller = TextEditingController();
    final selectedId = await showDialog<String>(
      context: context,
      builder: (ctx) => StatefulBuilder(
        builder: (ctx, setDialogState) {
          final query = controller.text.trim().toLowerCase();
          final results = snap.messages.reversed.where((message) {
            if (query.isEmpty) return true;
            final haystack = [
              message.text,
              message.nickname,
              message.attachment?.name ?? '',
              _messagePreview(message),
            ].join(' ').toLowerCase();
            return haystack.contains(query);
          }).toList();
          return AlertDialog(
            title: const Text('Поиск по чату'),
            content: SizedBox(
              width: 420,
              height: 420,
              child: Column(
                children: [
                  TextField(
                    controller: controller,
                    autofocus: true,
                    onChanged: (_) => setDialogState(() {}),
                    decoration: const InputDecoration(
                      hintText: 'Текст сообщения, файл, ник…',
                      prefixIcon: Icon(Icons.search_rounded, size: 19),
                    ),
                  ),
                  const SizedBox(height: 10),
                  Expanded(
                    child: results.isEmpty
                        ? const Center(
                            child: Text(
                              'Ничего не найдено',
                              style: TextStyle(color: VolnaColors.textMuted),
                            ),
                          )
                        : ListView.builder(
                            itemCount: results.length,
                            itemBuilder: (_, index) {
                              final message = results[index];
                              final who = message.mine
                                  ? 'Вы'
                                  : (message.nickname.isEmpty
                                      ? 'Участник'
                                      : message.nickname);
                              return ListTile(
                                dense: true,
                                contentPadding: EdgeInsets.zero,
                                title: Text(
                                  _messagePreview(message),
                                  maxLines: 2,
                                  overflow: TextOverflow.ellipsis,
                                  style: const TextStyle(fontSize: 13),
                                ),
                                subtitle: Text(
                                  '$who · ${_formatTime(message.sentAtMs)}',
                                  style: const TextStyle(fontSize: 11),
                                ),
                                onTap: () => Navigator.pop(ctx, message.id),
                              );
                            },
                          ),
                  ),
                ],
              ),
            ),
            actions: [
              TextButton(
                onPressed: () => Navigator.pop(ctx),
                child: const Text('Закрыть'),
              ),
            ],
          );
        },
      ),
    );
    controller.dispose();
    if (selectedId != null && mounted) {
      final current = _snapshot;
      if (current != null) _jumpToMessage(current, selectedId);
    }
  }

  Future<void> _editMessage(_ChatMessage message) async {
    final controller = TextEditingController(text: message.text);
    final next = await showDialog<String>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Изменить сообщение'),
        content: SizedBox(
          width: 420,
          child: TextField(
            controller: controller,
            autofocus: true,
            minLines: 1,
            maxLines: 6,
            maxLength: 4000,
            decoration: const InputDecoration(
              hintText: 'Новый текст сообщения',
            ),
          ),
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx),
            child: const Text('Отмена'),
          ),
          FilledButton(
            onPressed: () => Navigator.pop(ctx, controller.text),
            child: const Text('Сохранить'),
          ),
        ],
      ),
    );
    controller.dispose();
    if (next == null || !mounted) return;
    final text = next.trim();
    if (text.isEmpty) {
      _showMessage('Сообщение не может быть пустым');
      return;
    }
    if (text == message.text.trim()) return;
    try {
      await chatRoomAction(
        action: 'edit_message',
        target: jsonEncode({'id': message.id, 'text': text}),
        flag: false,
      );
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    }
  }

  Future<void> _showChatGallery(_Snapshot snap) async {
    final media = snap.messages
        .where((message) {
          final attachment = message.attachment;
          return attachment != null &&
              !attachment.cancelled &&
              (attachment.kind == 'image' || attachment.kind == 'video');
        })
        .toList()
        .reversed
        .toList();
    await showDialog<void>(
      context: context,
      builder: (ctx) => Dialog(
        backgroundColor: VolnaColors.surface,
        insetPadding: const EdgeInsets.all(14),
        shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(22)),
        child: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 640, maxHeight: 680),
          child: Column(
            children: [
              Padding(
                padding: const EdgeInsets.fromLTRB(16, 10, 6, 6),
                child: Row(
                  children: [
                    const Icon(
                      Icons.photo_library_rounded,
                      color: VolnaColors.aqua,
                      size: 20,
                    ),
                    const SizedBox(width: 8),
                    Expanded(
                      child: Text(
                        media.isEmpty
                            ? 'Галерея чата'
                            : 'Галерея чата · ${media.length}',
                        style: const TextStyle(
                          fontSize: 15.5,
                          fontWeight: FontWeight.w800,
                          color: VolnaColors.text,
                        ),
                      ),
                    ),
                    IconButton(
                      tooltip: 'Закрыть',
                      onPressed: () => Navigator.pop(ctx),
                      icon: const Icon(
                        Icons.close_rounded,
                        color: VolnaColors.textMuted,
                      ),
                    ),
                  ],
                ),
              ),
              Expanded(
                child: media.isEmpty
                    ? const Center(
                        child: Padding(
                          padding: EdgeInsets.all(24),
                          child: Text(
                            'В чате пока нет фото и видео',
                            textAlign: TextAlign.center,
                            style: TextStyle(color: VolnaColors.textMuted),
                          ),
                        ),
                      )
                    : GridView.builder(
                        padding: const EdgeInsets.fromLTRB(10, 0, 10, 12),
                        gridDelegate:
                            const SliverGridDelegateWithFixedCrossAxisCount(
                          crossAxisCount: 3,
                          mainAxisSpacing: 6,
                          crossAxisSpacing: 6,
                        ),
                        itemCount: media.length,
                        itemBuilder: (_, index) {
                          final attachment = media[index].attachment!;
                          return GestureDetector(
                            onTap: () => _showGalleryMedia(ctx, attachment),
                            child: ClipRRect(
                              borderRadius: BorderRadius.circular(12),
                              child: Container(
                                color: VolnaColors.surfaceHigh,
                                child: _galleryTile(attachment),
                              ),
                            ),
                          );
                        },
                      ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _galleryTile(_ChatAttachment attachment) {
    final path = attachment.path;
    if (path == null || path.isEmpty) {
      return Center(
        child: SizedBox(
          width: 22,
          height: 22,
          child: CircularProgressIndicator(
            strokeWidth: 2,
            value: attachment.chunks > 1 && attachment.progress > 0
                ? attachment.progress
                : null,
          ),
        ),
      );
    }
    if (attachment.kind == 'video') {
      return SizedBox.expand(
        child: _VideoThumb(path: path, fit: BoxFit.cover, showPlay: true),
      );
    }
    return SizedBox.expand(
      child: _LocalImage(path: path, fit: BoxFit.cover),
    );
  }

  Future<void> _showGalleryMedia(
    BuildContext dialogContext,
    _ChatAttachment attachment,
  ) async {
    final path = attachment.path;
    if (path == null || path.isEmpty) return;
    await showDialog<void>(
      context: dialogContext,
      barrierColor: Colors.black.withValues(alpha: 0.86),
      builder: (ctx) => Dialog(
        backgroundColor: Colors.black,
        insetPadding: const EdgeInsets.all(12),
        child: Stack(
          children: [
            Padding(
              padding: const EdgeInsets.fromLTRB(8, 8, 8, 54),
              child: Center(
                child: attachment.kind == 'video'
                    ? _VideoThumb(
                        path: path,
                        fit: BoxFit.contain,
                        showPlay: true,
                        large: true,
                      )
                    : InteractiveViewer(
                        child: _LocalImage(path: path, fit: BoxFit.contain),
                      ),
              ),
            ),
            Positioned(
              right: 4,
              top: 4,
              child: Row(
                children: [
                  IconButton(
                    tooltip: 'Сохранить',
                    onPressed: () => _saveAttachmentToDevice(ctx, attachment),
                    icon: const Icon(
                      Icons.download_rounded,
                      color: Colors.white,
                    ),
                  ),
                  IconButton(
                    tooltip: 'Закрыть',
                    onPressed: () => Navigator.pop(ctx),
                    icon: const Icon(
                      Icons.close_rounded,
                      color: Colors.white,
                    ),
                  ),
                ],
              ),
            ),
            Positioned(
              left: 12,
              right: 12,
              bottom: 10,
              child: Row(
                mainAxisAlignment: MainAxisAlignment.center,
                children: [
                  FilledButton.icon(
                    onPressed: () => _saveAttachmentToDevice(ctx, attachment),
                    icon: const Icon(Icons.download_rounded, size: 17),
                    label: Text(
                      attachment.kind == 'video'
                          ? 'Сохранить видео'
                          : 'Сохранить фото',
                    ),
                  ),
                  if (attachment.kind == 'video') ...[
                    const SizedBox(width: 10),
                    OutlinedButton.icon(
                      onPressed: () => _openAttachment(ctx, path),
                      icon: const Icon(Icons.play_arrow_rounded, size: 18),
                      label: const Text('Открыть'),
                      style: OutlinedButton.styleFrom(
                        foregroundColor: Colors.white,
                        side: const BorderSide(color: Colors.white54),
                      ),
                    ),
                  ],
                ],
              ),
            ),
          ],
        ),
      ),
    );
  }

  Future<void> _saveAttachmentToDevice(
    BuildContext context,
    _ChatAttachment attachment,
  ) =>
      _saveAttachment(context, attachment);

  Widget _pinnedBar(_Snapshot snap) {
    final pinned = snap.pinnedIds
        .where((id) => snap.messages.any((message) => message.id == id))
        .toList();
    if (pinned.isEmpty) return const SizedBox.shrink();
    final first = snap.messages.firstWhere((message) => message.id == pinned.first);
    final who = first.mine
        ? 'Вы'
        : (first.nickname.isEmpty ? 'Участник' : first.nickname);
    return Container(
      padding: const EdgeInsets.fromLTRB(12, 7, 4, 7),
      decoration: BoxDecoration(
        color: volnaLiquidGlass
            ? Colors.white.withValues(alpha: 0.10)
            : VolnaColors.surfaceHigh.withValues(alpha: 0.75),
        borderRadius: BorderRadius.circular(16),
        border: Border.all(
          color: volnaLiquidGlass
              ? Colors.white.withValues(alpha: 0.2)
              : VolnaColors.strokeSoft,
        ),
      ),
      child: Row(
        children: [
          const Icon(
            Icons.push_pin_rounded,
            size: 17,
            color: VolnaColors.amber,
          ),
          const SizedBox(width: 8),
          Expanded(
            child: InkWell(
              onTap: () => _jumpToMessage(snap, first.id),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                mainAxisSize: MainAxisSize.min,
                children: [
                  Text(
                    pinned.length > 1
                        ? 'Закреплённые · ${pinned.length}'
                        : 'Закреплённое сообщение',
                    style: const TextStyle(
                      fontSize: 10.5,
                      fontWeight: FontWeight.w700,
                      color: VolnaColors.amber,
                    ),
                  ),
                  const SizedBox(height: 1),
                  Text(
                    '$who: ${_messagePreview(first)}',
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(
                      fontSize: 12.5,
                      color: VolnaColors.text,
                    ),
                  ),
                ],
              ),
            ),
          ),
          IconButton(
            tooltip: 'Открепить',
            visualDensity: VisualDensity.compact,
            onPressed: () async {
              await _roomAction('pin_message', first.id, false);
              await _poll();
            },
            icon: const Icon(
              Icons.close_rounded,
              size: 17,
              color: VolnaColors.textMuted,
            ),
          ),
        ],
      ),
    );
  }

  void _startReply(_ChatMessage message) {
    if (message.id.isEmpty) return;
    setState(() => _replyingTo = message);
    unawaited(_silentAction('reply', message.id, false));
    _inputFocus.requestFocus();
  }

  void _cancelReply() {
    if (_replyingTo == null) return;
    setState(() => _replyingTo = null);
    unawaited(_silentAction('reply', '', false));
  }

  void _stopTyping() {
    _typingTimer?.cancel();
    _typingTimer = null;
    if (_typingSent) {
      _typingSent = false;
      unawaited(_silentAction('typing', '', false));
    }
  }

  void _onComposerChanged(String value) {
    if (_snapshot?.phase != 'connected') return;
    if (value.trim().isEmpty) {
      _stopTyping();
      return;
    }
    final now = DateTime.now();
    if (!_typingSent || now.difference(_lastTypingSent).inMilliseconds >= 1800) {
      _typingSent = true;
      _lastTypingSent = now;
      unawaited(_silentAction('typing', '', true));
    }
    _typingTimer?.cancel();
    _typingTimer = Timer(const Duration(milliseconds: 3200), _stopTyping);
  }

  void _maybeScroll(_Snapshot snap) {
    final last = snap.messages.isEmpty ? null : snap.messages.last;
    final key =
        '${snap.phase}|${snap.messages.length}|${last?.senderId}|${last?.sentAtMs}|${last?.text.hashCode}';
    if (key == _scrollKey || snap.messages.isEmpty) {
      _scrollKey = key;
      return;
    }
    _scrollKey = key;
    final isOwn = last?.mine ?? false;
    final nearBottom =
        !_scroll.hasClients || _scroll.position.pixels < 160;
    if (!isOwn && !nearBottom) return;
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted || !_scroll.hasClients) return;
      // Список перевёрнут (reverse: true): 0 — это самый низ чата.
      _scroll.animateTo(
        0,
        duration: const Duration(milliseconds: 220),
        curve: Curves.easeOutCubic,
      );
    });
  }

  // -------------------------------------------------------------------------
  // Доступ: без входа в VK (VK Teams) или с аккаунтом VK
  // -------------------------------------------------------------------------

  Future<void> _refreshVkStatus() async {
    final has = await VkAuth.has();
    if (mounted) setState(() => _vkLoggedIn = has);
  }

  Future<bool> _loginVk() async {
    if (_vkBusy) return false;
    setState(() => _vkBusy = true);
    final error = await VkAuth.login();
    if (!mounted) return false;
    setState(() => _vkBusy = false);
    await _refreshVkStatus();
    if (error != null) {
      _showMessage('Не удалось войти в VK: $error');
      return false;
    }
    final notice = VkAuth.lastNotice;
    _showMessage(
      notice == null ? 'Вход в VK выполнен' : 'Вход в VK выполнен. $notice',
    );
    return true;
  }

  Future<void> _logoutVk() async {
    if (_vkBusy) return;
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Выйти из аккаунта VK?'),
        content: const Text(
          'Сохранённый токен VK будет удалён с этого устройства. Для комнат '
          'в режиме «С входом в VK» понадобится войти заново.',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx, false),
            child: const Text('Отмена'),
          ),
          FilledButton(
            style: FilledButton.styleFrom(
              backgroundColor: VolnaColors.coral,
              foregroundColor: const Color(0xFF1C0509),
            ),
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('Выйти'),
          ),
        ],
      ),
    );
    if (confirmed != true || !mounted) return;
    setState(() => _vkBusy = true);
    final ok = await VkAuth.delete();
    if (!mounted) return;
    setState(() => _vkBusy = false);
    await _refreshVkStatus();
    _showMessage(
      ok
          ? 'Вы вышли из VK'
          : 'Не удалось полностью удалить данные входа VK с устройства',
    );
  }

  /// Токен для ядра: пустая строка в режиме без входа в VK (гостевой доступ
  /// VK Teams) или токен аккаунта VK в режиме «С входом в VK».
  Future<String?> _ensureAccessToken() async {
    if (!_useVkLogin) return '';
    final existing = await VkAuth.get();
    if (existing != null && existing.trim().isNotEmpty) {
      return existing.trim();
    }
    if (!mounted) return null;
    final accepted = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Вход в VK'),
        content: const Text(
          'Выбран режим «С входом в VK». Войдите в аккаунт VK, чтобы '
          'создавать комнаты и подключаться к ним, или переключитесь на '
          'режим «Без входа в VK».',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx, false),
            child: const Text('Отмена'),
          ),
          FilledButton(
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('Войти в VK'),
          ),
        ],
      ),
    );
    if (accepted != true || !mounted) return null;
    final ok = await _loginVk();
    if (!ok) return null;
    final token = await VkAuth.get();
    return (token != null && token.trim().isNotEmpty) ? token.trim() : null;
  }

  // -------------------------------------------------------------------------
  // Действия
  // -------------------------------------------------------------------------

  Future<void> _showAddMenu() async {
    if (_busy || !mounted) return;
    final choice = await showModalBottomSheet<String>(
      context: context,
      backgroundColor: VolnaColors.surface,
      shape: const RoundedRectangleBorder(
        borderRadius: BorderRadius.vertical(top: Radius.circular(22)),
      ),
      builder: (ctx) => SafeArea(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            const SizedBox(height: 8),
            ListTile(
              leading: const Icon(
                Icons.person_add_alt_1_rounded,
                color: VolnaColors.aqua,
              ),
              title: const Text('Новый личный чат'),
              subtitle: const Text('Один друг, постоянный звонок и QR-приглашение'),
              onTap: () => Navigator.pop(ctx, 'personal'),
            ),
            ListTile(
              leading: const Icon(
                Icons.groups_rounded,
                color: VolnaColors.violet,
              ),
              title: const Text('Создать группу'),
              subtitle: const Text('Групповая комната со ссылкой-приглашением'),
              onTap: () => Navigator.pop(ctx, 'group'),
            ),
            ListTile(
              leading: const Icon(
                Icons.qr_code_scanner_rounded,
                color: VolnaColors.amber,
              ),
              title: const Text('Войти по приглашению / добавить друга'),
              subtitle: const Text('QR-код, ссылка или код из приглашения'),
              onTap: () => Navigator.pop(ctx, 'invite'),
            ),
            const SizedBox(height: 6),
          ],
        ),
      ),
    );
    if (!mounted || choice == null) return;
    if (choice == 'personal') {
      await _createPersonalChat();
    } else if (choice == 'group') {
      await _showCreateGroupDialog();
    } else if (choice == 'invite') {
      await _showAddFriendDialog();
    }
  }

  Future<void> _showCreateGroupDialog() async {
    if (_busy) return;
    final nick = await _ensureProfileNickname();
    if (nick == null || nick.isEmpty || !mounted) return;
    final passCtrl = TextEditingController();
    final linkCtrl = TextEditingController();
    final result = await showDialog<({String password, String link})>(
      context: context,
      builder: (ctx) {
        void submit() => Navigator.pop(
              ctx,
              (password: passCtrl.text, link: linkCtrl.text.trim()),
            );
        return AlertDialog(
          title: const Text('Создать группу'),
          content: SizedBox(
            width: 400,
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                TextField(
                  controller: passCtrl,
                  autofocus: true,
                  obscureText: true,
                  onSubmitted: (_) => submit(),
                  decoration: const InputDecoration(
                    labelText: 'Пароль комнаты (необязательно)',
                    helperText: 'Если оставить пустым, вход будет только по ссылке-приглашению.',
                  ),
                ),
                const SizedBox(height: 12),
                TextField(
                  controller: linkCtrl,
                  decoration: const InputDecoration(
                    labelText: 'Ссылка на существующий VK-звонок (необязательно)',
                    hintText: 'Оставьте пустым — звонок создастся сам',
                  ),
                ),
              ],
            ),
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.pop(ctx),
              child: const Text('Отмена'),
            ),
            FilledButton(
              onPressed: submit,
              child: const Text('Создать'),
            ),
          ],
        );
      },
    );
    passCtrl.dispose();
    linkCtrl.dispose();
    if (result == null || !mounted) return;
    final password = result.password;
    if (password.isNotEmpty && password.length < 4) {
      _showMessage('Пароль должен быть не короче 4 символов или пустым');
      return;
    }
    await _disconnectForSwitch();
    if (!mounted) return;
    final token = await _ensureAccessToken();
    if (token == null || !mounted) return;
    setState(() => _busy = true);
    try {
      await chatCreateRoom(
        accessToken: token,
        link: result.link.isEmpty ? null : result.link,
        nickname: nick,
        password: password,
      );
      _roomPassword = password;
      _pendingPersonalMode = '';
      _pendingPersonalPassword = '';
      _pendingPersonalInvite = false;
      _navTab = 0;
      _minimized = false;
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _joinGroupInvite({
    required String link,
    String? password,
  }) async {
    if (_busy) return;
    var value = password ?? '';
    if (value.isEmpty) {
      final passCtrl = TextEditingController();
      final entered = await showDialog<String>(
        context: context,
        builder: (ctx) => AlertDialog(
          title: const Text('Пароль комнаты'),
          content: SizedBox(
            width: 360,
            child: TextField(
              controller: passCtrl,
              autofocus: true,
              obscureText: true,
              onSubmitted: (_) => Navigator.pop(ctx, passCtrl.text),
              decoration: const InputDecoration(
                labelText: 'Пароль из приглашения (если задан)',
              ),
            ),
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.pop(ctx),
              child: const Text('Отмена'),
            ),
            TextButton(
              onPressed: () => Navigator.pop(ctx, ''),
              child: const Text('Без пароля'),
            ),
            FilledButton(
              onPressed: () => Navigator.pop(ctx, passCtrl.text),
              child: const Text('Войти'),
            ),
          ],
        ),
      );
      passCtrl.dispose();
      if (entered == null || !mounted) return;
      value = entered;
    }
    if (value.isNotEmpty && value.length < 4) {
      _showMessage('Пароль должен быть не короче 4 символов или пустым');
      return;
    }
    final nick = await _ensureProfileNickname();
    if (nick == null || nick.isEmpty || !mounted) return;
    await _disconnectForSwitch();
    if (!mounted) return;
    final token = await _ensureAccessToken();
    if (token == null || !mounted) return;
    setState(() => _busy = true);
    try {
      await chatJoinRoom(
        accessToken: token,
        link: link,
        nickname: nick,
        password: value,
      );
      _roomPassword = value;
      _pendingPersonalMode = '';
      _pendingPersonalPassword = '';
      _pendingPersonalInvite = false;
      _navTab = 0;
      _minimized = false;
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  // -------------------------------------------------------------------------
  // Вложения: фото, видео, файлы и голосовые
  // -------------------------------------------------------------------------

  Future<void> _showAttachmentMenu() async {
    if (_sendingAttachment || !mounted) return;
    final choice = await showModalBottomSheet<String>(
      context: context,
      backgroundColor: VolnaColors.surface,
      shape: const RoundedRectangleBorder(
        borderRadius: BorderRadius.vertical(top: Radius.circular(22)),
      ),
      builder: (ctx) => SafeArea(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            const SizedBox(height: 8),
            ListTile(
              leading: const Icon(Icons.photo_rounded, color: VolnaColors.aqua),
              title: const Text('Фото'),
              subtitle: const Text('Картинка из галереи или файл изображения'),
              onTap: () => Navigator.pop(ctx, 'image'),
            ),
            ListTile(
              leading: const Icon(
                Icons.video_library_rounded,
                color: VolnaColors.violet,
              ),
              title: const Text('Видео'),
              subtitle: Text(
                Platform.isAndroid || Platform.isIOS
                    ? 'Видеофайл с устройства · сжимается перед отправкой'
                    : 'Видеофайл с устройства',
              ),
              onTap: () => Navigator.pop(ctx, 'video'),
            ),
            ListTile(
              leading: const Icon(
                Icons.insert_drive_file_rounded,
                color: VolnaColors.amber,
              ),
              title: const Text('Файл'),
              subtitle: const Text('Любой документ до 20 МБ'),
              onTap: () => Navigator.pop(ctx, 'file'),
            ),
            ListTile(
              leading: const Icon(
                Icons.mic_rounded,
                color: VolnaColors.coral,
              ),
              title: const Text('Голосовое сообщение'),
              subtitle: const Text('Записать голос с микрофона'),
              onTap: () => Navigator.pop(ctx, 'voice'),
            ),
            const SizedBox(height: 8),
          ],
        ),
      ),
    );
    if (choice == null || !mounted) return;
    if (choice == 'voice') {
      await _startVoiceRecording();
    } else {
      await _pickAndSend(choice);
    }
  }

  Future<void> _pickAndSend(String kind) async {
    if (_sendingAttachment || !mounted) return;
    var showBusy = false;
    try {
      final type = switch (kind) {
        'image' => FileType.image,
        'video' => FileType.video,
        _ => FileType.any,
      };
      final picked = await FilePicker.pickFile(type: type);
      if (picked == null || !mounted) return;
      final path = picked.path;
      if (path == null) {
        _showMessage('Не удалось получить доступ к выбранному файлу');
        return;
      }
      final file = File(path);
      final length = await file.length();
      if (length <= 0) {
        _showMessage('Файл пустой');
        return;
      }
      if (mounted) {
        setState(() => _sendingAttachment = true);
        showBusy = true;
      }
      const maxBytes = 20 * 1024 * 1024;
      var bytes = Uint8List(0);
      var sendName = picked.name;
      var sendMime = mimeFromFileName(picked.name, kind);
      var sendKind = kind;
      if (kind == 'video' && (Platform.isAndroid || Platform.isIOS)) {
        // Крупные видео сжимаем до 720p перед отправкой (до проверки лимита
        // 20 МБ — исходник может быть больше). Если сжатие не удалось или
        // результат больше оригинала, отправляем оригинал.
        if (length > 2 * 1024 * 1024) {
          final compressed = await MediaTools.compressVideo(path);
          if (compressed != null && compressed.size < length) {
            final dot = picked.name.lastIndexOf('.');
            final base = dot > 0 ? picked.name.substring(0, dot) : picked.name;
            sendName = '$base.mp4';
            sendMime = 'video/mp4';
            sendKind = 'video';
            if (compressed.size < length * 0.9 && mounted) {
              _showMessage(
                'Видео сжато: ${_formatSize(length)} → ${_formatSize(compressed.size)}',
              );
            }
            try {
              final outFile = File(compressed.path);
              bytes = await outFile.readAsBytes();
              await outFile.delete();
            } catch (_) {
              bytes = Uint8List(0);
            }
          }
        }
      }
      if (bytes.isEmpty) {
        if (length > maxBytes) {
          _showMessage('Файл слишком большой: максимум 20 МБ');
          return;
        }
        bytes = await file.readAsBytes();
        if (kind == 'image' &&
            bytes.length > 80 * 1024 &&
            !picked.name.toLowerCase().endsWith('.gif')) {
          final originalLength = bytes.length;
          final source = bytes;
          try {
            final compressed =
                await Isolate.run(() => compressPhotoBytes(source));
            if (compressed != null &&
                compressed.isNotEmpty &&
                compressed.length < originalLength) {
              bytes = compressed;
              final dot = picked.name.lastIndexOf('.');
              final base = dot > 0 ? picked.name.substring(0, dot) : picked.name;
              sendName = '$base.jpg';
              sendMime = 'image/jpeg';
              if (originalLength - compressed.length > originalLength * 0.15 &&
                  mounted) {
                _showMessage(
                  'Фото сжато: ${_formatSize(originalLength)} → ${_formatSize(compressed.length)}',
                );
              }
            }
          } catch (_) {
            // Не удалось декодировать картинку — отправим оригинал.
          }
        }
      }
      if (bytes.length > maxBytes) {
        _showMessage('Файл слишком большой: максимум 20 МБ');
        return;
      }
      await _sendAttachmentBytes(
        kind: sendKind,
        name: sendName,
        mime: sendMime,
        bytes: bytes,
        durationMs: 0,
      );
    } catch (error) {
      _showMessage('Не удалось выбрать файл: $error');
    } finally {
      if (showBusy && mounted) {
        setState(() => _sendingAttachment = false);
      }
    }
  }

  Future<void> _sendAttachmentBytes({
    required String kind,
    required String name,
    required String mime,
    required Uint8List bytes,
    required int durationMs,
  }) async {
    if (!mounted) return;
    setState(() => _sendingAttachment = true);
    try {
      await chatSendAttachment(
        kind: kind,
        name: name,
        mime: mime,
        data: bytes,
        durationMs: BigInt.from(durationMs),
      );
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    } finally {
      if (mounted) setState(() => _sendingAttachment = false);
    }
  }

  Future<void> _startVoiceRecording() async {
    if (_recording) return;
    try {
      final allowed = await _recorder.hasPermission();
      if (!allowed) {
        _showMessage('Нужно разрешение на доступ к микрофону');
        return;
      }
      final temp = await Directory.systemTemp.createTemp('volna_voice_');
      final base =
          '${temp.path}${Platform.pathSeparator}voice_${DateTime.now().millisecondsSinceEpoch}';
      try {
        await _recorder.start(
          const RecordConfig(
            encoder: AudioEncoder.aacLc,
            bitRate: 64000,
            sampleRate: 44100,
            numChannels: 1,
          ),
          path: '$base.m4a',
        );
        _voiceMime = 'audio/mp4';
        _voiceExt = 'm4a';
      } catch (_) {
        // На устройстве без AAC-энкодера остаётся несжатый WAV.
        try {
          await _recorder.stop();
        } catch (_) {}
        await _recorder.start(
          const RecordConfig(encoder: AudioEncoder.wav, numChannels: 1),
          path: '$base.wav',
        );
        _voiceMime = 'audio/wav';
        _voiceExt = 'wav';
      }
      if (!mounted) return;
      setState(() {
        _recording = true;
        _recordElapsed = Duration.zero;
      });
      _recordTimer?.cancel();
      _recordTimer = Timer.periodic(const Duration(seconds: 1), (_) {
        if (mounted) {
          setState(() => _recordElapsed += const Duration(seconds: 1));
        }
      });
    } catch (error) {
      _showMessage('Не удалось начать запись: $error');
    }
  }

  Future<void> _stopVoiceRecording({required bool send}) async {
    if (!_recording) return;
    _recordTimer?.cancel();
    _recordTimer = null;
    final elapsed = _recordElapsed;
    String? path;
    try {
      path = await _recorder.stop();
    } catch (_) {}
    if (mounted) {
      setState(() {
        _recording = false;
        _recordElapsed = Duration.zero;
      });
    }
    if (path == null) return;
    final file = File(path);
    try {
      if (!send) {
        if (await file.exists()) await file.delete();
        return;
      }
      if (!await file.exists()) {
        _showMessage('Запись не сохранилась');
        return;
      }
      final bytes = await file.readAsBytes();
      if (bytes.isEmpty) {
        _showMessage('Запись получилась пустой');
        return;
      }
      final durationMs = elapsed.inMilliseconds > 0
          ? elapsed.inMilliseconds
          : 1000;
      await _sendAttachmentBytes(
        kind: 'voice',
        name: 'voice_${DateTime.now().millisecondsSinceEpoch}.$_voiceExt',
        mime: _voiceMime,
        bytes: bytes,
        durationMs: durationMs,
      );
      unawaited(file.delete().then((_) {}, onError: (_) {}));
    } catch (error) {
      _showMessage('Не удалось отправить голосовое: $error');
    }
  }

  Future<void> _cancelAttachment(String uploadId) async {
    try {
      await chatCancelAttachment(uploadId: uploadId);
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    }
  }

  Future<void> _roomAction(String action, String target, bool flag) async {
    try {
      await chatRoomAction(action: action, target: target, flag: flag);
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    }
  }

  Future<void> _confirmRemoveMember(_Member member) async {
    var ban = false;
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (ctx) => StatefulBuilder(
        builder: (ctx, setDialogState) => AlertDialog(
          title: const Text('Удалить участника?'),
          content: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                'Участник ${member.nickname} будет отключён от комнаты.',
                style: const TextStyle(color: VolnaColors.textMuted, height: 1.4),
              ),
              const SizedBox(height: 8),
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                value: ban,
                title: const Text('Забанить в комнате'),
                subtitle: const Text('Не пускать снова с этим ником'),
                onChanged: (value) => setDialogState(() => ban = value),
              ),
            ],
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.pop(ctx, false),
              child: const Text('Отмена'),
            ),
            FilledButton(
              style: FilledButton.styleFrom(
                backgroundColor: VolnaColors.coral,
                foregroundColor: const Color(0xFF1C0509),
              ),
              onPressed: () => Navigator.pop(ctx, true),
              child: Text(ban ? 'Удалить и забанить' : 'Удалить'),
            ),
          ],
        ),
      ),
    );
    if (confirmed == true) {
      await _roomAction('remove_member', member.id, ban);
    }
  }

  Future<void> _confirmDeleteMessage(_ChatMessage message) async {
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Удалить сообщение?'),
        content: const Text(
          'Сообщение будет удалено у всех участников комнаты.',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx, false),
            child: const Text('Отмена'),
          ),
          FilledButton(
            style: FilledButton.styleFrom(
              backgroundColor: VolnaColors.coral,
              foregroundColor: const Color(0xFF1C0509),
            ),
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('Удалить'),
          ),
        ],
      ),
    );
    if (confirmed == true) {
      await _roomAction('delete_message', message.id, false);
    }
  }

  Future<void> _confirmTransferOwner(_Member member) async {
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Передать владельца?'),
        content: Text(
          'Участник ${member.nickname} станет новым владельцем комнаты. '
          'Комната продолжит работать без вас; вы выйдете из неё и сможете '
          'вернуться как обычный участник.',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx, false),
            child: const Text('Отмена'),
          ),
          FilledButton(
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('Передать'),
          ),
        ],
      ),
    );
    if (confirmed != true) return;
    try {
      await chatRoomAction(
        action: 'transfer_owner',
        target: member.id,
        flag: false,
      );
    } catch (error) {
      _showMessage(_cleanError(error));
    }
    await _poll();
    await _refreshSavedRooms();
  }

  Future<void> _confirmDeleteRoom() async {
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Удалить комнату?'),
        content: const Text(
          'Комната будет закрыта для всех участников, а её локальные данные и '
          'история удалены с этого устройства без возможности восстановления.',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx, false),
            child: const Text('Отмена'),
          ),
          FilledButton(
            style: FilledButton.styleFrom(
              backgroundColor: VolnaColors.coral,
              foregroundColor: const Color(0xFF1C0509),
            ),
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('Удалить комнату'),
          ),
        ],
      ),
    );
    if (confirmed == true) {
      try {
        await chatRoomAction(action: 'delete_room', target: '', flag: false);
      } catch (error) {
        _showMessage(_cleanError(error));
      }
      await _poll();
      await _refreshSavedRooms();
    }
  }

  Future<void> _approve(String instanceId) async {
    try {
      await chatApprove(instanceId: instanceId);
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    }
  }

  Future<void> _reject(String instanceId) async {
    try {
      await chatReject(instanceId: instanceId);
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    }
  }

  Future<void> _send() async {
    final text = _messageInput.text.trim();
    if (text.isEmpty || _sending) return;
    setState(() => _sending = true);
    _stopTyping();
    try {
      await chatSendText(text: text);
      _messageInput.clear();
      if (mounted) setState(() => _replyingTo = null);
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    } finally {
      if (mounted) setState(() => _sending = false);
    }
  }

  /// Закрывает текущее подключение перед созданием/входом в другой чат.
  /// Раньше Rust отклонял создание новой комнаты, пока открыта старая;
  /// теперь переключение происходит автоматически.
  Future<void> _disconnectForSwitch() async {
    final snap = _snapshot;
    if (snap == null || snap.phase == 'idle' || snap.phase == 'failed') return;
    try {
      await chatDisconnect();
    } catch (_) {}
    _minimized = false;
    _roomPassword = '';
    _pendingPersonalMode = '';
    _pendingPersonalPassword = '';
    _pendingPersonalInvite = false;
    _replyingTo = null;
    _stopTyping();
    _lastReadIncoming = 0;
    _notifyRoomId = '';
    _profileSyncedRoomId = '';
    _profileSyncedSig = '';
    _navTab = 0;
    await _poll();
    await _refreshSavedRooms();
  }

  Future<void> _disconnect() async {
    if (_busy) return;
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Выйти из комнаты?'),
        content: const Text(
          'Комната останется сохранённой на устройстве, но локальная история '
          'переписки при выходе удаляется — при возврате её пришлют участники '
          'комнаты. Если вы владелец, комната продолжит работать без '
          'владельца: владение никому не передаётся. Чтобы остаться в звонке '
          'и комнате, просто сверните чат.',
        ),
        actions: [
          TextButton(
            onPressed: () {
              Navigator.pop(ctx, false);
              if (mounted) setState(() => _minimized = true);
            },
            child: const Text('Выйти из чата (остаться в звонке)'),
          ),
          TextButton(
            onPressed: () => Navigator.pop(ctx, false),
            child: const Text('Остаться'),
          ),
          FilledButton(
            style: FilledButton.styleFrom(
              backgroundColor: VolnaColors.coral,
              foregroundColor: const Color(0xFF1C0509),
            ),
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('Выйти'),
          ),
        ],
      ),
    );
    if (confirmed != true || !mounted) return;
    setState(() => _busy = true);
    try {
      await chatDisconnect();
    } catch (error) {
      _showMessage(_cleanError(error));
    } finally {
      if (mounted) setState(() => _busy = false);
    }
    _messageInput.clear();
    _stopTyping();
    _roomPassword = '';
    _pendingPersonalMode = '';
    _pendingPersonalPassword = '';
    _pendingPersonalInvite = false;
    _replyingTo = null;
    _minimized = false;
    _lastReadIncoming = 0;
    _scrollKey = '';
    await _poll();
    await _refreshSavedRooms();
  }

  Future<void> _refreshSavedRooms() async {
    if (!_rustReady) return;
    try {
      final raw = await chatSavedRooms();
      final list = (jsonDecode(raw) as List<dynamic>)
          .whereType<Map<String, dynamic>>()
          .map(_SavedRoom.fromJson)
          .toList();
      if (!mounted) return;
      if (((_snapshot?.phase ?? 'idle') == 'idle') &&
          _pendingPersonalMode.isEmpty) {
        final savedIds = list.map((room) => room.roomId).toSet();
        final stale = ProfileStore.personal.keys
            .where((roomId) => !savedIds.contains(roomId))
            .toList();
        for (final roomId in stale) {
          await ProfileStore.removePersonal(roomId);
        }
      }
      if (!mounted) return;
      setState(() {
        _savedRooms = list;
        _savedLoading = false;
      });
    } catch (_) {
      if (mounted) setState(() => _savedLoading = false);
    }
  }

  String _randomPassword() {
    final rng = Random.secure();
    final chars = 'abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789';
    return List.generate(12, (_) => chars[rng.nextInt(chars.length)]).join();
  }

  Future<String?> _pickAvatarBase64() async {
    try {
      final picked = await FilePicker.pickFile(type: FileType.image);
      if (picked == null) return null;
      final path = picked.path;
      if (path == null) return null;
      final bytes = await File(path).readAsBytes();
      if (bytes.isEmpty) return null;
      final source = bytes;
      final compressed = await Isolate.run(() => compressAvatarBytes(source));
      if (compressed == null || compressed.isEmpty) return null;
      return base64Encode(compressed);
    } catch (error) {
      _showMessage('Не удалось загрузить аватар: $error');
      return null;
    }
  }

  Future<void> _showProfileEditor() async {
    final nickCtrl = TextEditingController(text: _profileNickname);
    final bioCtrl = TextEditingController(text: _profileBio);
    var avatar = _profileAvatar;
    final saved = await showDialog<bool>(
      context: context,
      builder: (ctx) => StatefulBuilder(
        builder: (ctx, setDialogState) {
          return AlertDialog(
            title: const Text('Мой профиль'),
            content: SizedBox(
              width: 360,
              child: Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  Row(
                    children: [
                      _AvatarView(
                        avatar: avatar,
                        initial: (nickCtrl.text.trim().isEmpty
                                ? '?'
                                : nickCtrl.text.trim().substring(0, 1))
                            .toUpperCase(),
                        color: VolnaColors.aqua,
                        size: 64,
                      ),
                      const SizedBox(width: 14),
                      Expanded(
                        child: OutlinedButton.icon(
                          onPressed: () async {
                            final picked = await _pickAvatarBase64();
                            if (picked != null) {
                              setDialogState(() => avatar = picked);
                            }
                          },
                          icon: const Icon(Icons.photo_camera_rounded, size: 17),
                          label: const Text('Выбрать аватар'),
                        ),
                      ),
                      if (avatar.isNotEmpty)
                        IconButton(
                          tooltip: 'Убрать аватар',
                          onPressed: () =>
                              setDialogState(() => avatar = ''),
                          icon: const Icon(
                            Icons.delete_outline_rounded,
                            color: VolnaColors.coral,
                          ),
                        ),
                    ],
                  ),
                  const SizedBox(height: 14),
                  TextField(
                    controller: nickCtrl,
                    maxLength: 32,
                    textInputAction: TextInputAction.done,
                    onChanged: (_) => setDialogState(() {}),
                    onSubmitted: (_) => Navigator.pop(ctx, true),
                    decoration: const InputDecoration(
                      labelText: 'Ник',
                      hintText: 'Например, Алексей',
                      counterText: '',
                    ),
                  ),
                  const SizedBox(height: 12),
                  TextField(
                    controller: bioCtrl,
                    maxLength: 200,
                    maxLines: 3,
                    minLines: 2,
                    decoration: const InputDecoration(
                      labelText: 'Описание профиля',
                      hintText: 'Немного о себе — видно собеседникам',
                    ),
                  ),
                  const SizedBox(height: 4),
                  const Text(
                    'Ник, аватар и описание сохраняются на устройстве и '
                    'подставляются автоматически в личных и групповых чатах.',
                    style: TextStyle(
                      color: VolnaColors.textFaint,
                      fontSize: 11.5,
                      height: 1.35,
                    ),
                  ),
                ],
              ),
            ),
            actions: [
              TextButton(
                onPressed: () => Navigator.pop(ctx, false),
                child: const Text('Отмена'),
              ),
              FilledButton(
                onPressed: () => Navigator.pop(ctx, true),
                child: const Text('Сохранить'),
              ),
            ],
          );
        },
      ),
    );
    final nickname = nickCtrl.text.trim();
    final bio = bioCtrl.text.trim();
    nickCtrl.dispose();
    bioCtrl.dispose();
    if (saved != true || !mounted) return;
    if (nickname.isEmpty) {
      _showMessage('Введите ник');
      return;
    }
    await _saveProfile(nickname, avatar, bio: bio);
  }

  Future<void> _saveProfile(String nickname, String avatar, {String? bio}) async {
    final nextBio = (bio ?? _profileBio).trim();
    final profile = UserProfile(
      nickname: nickname,
      avatar: avatar,
      bio: nextBio,
    );
    await ProfileStore.saveProfile(profile);
    if (!mounted) return;
    setState(() {
      _profileNickname = nickname;
      _profileAvatar = avatar;
      _profileBio = nextBio;
      _profileNicknameCtrl.text = nickname;
      _profileBioCtrl.text = nextBio;
      _profileSyncedSig = '';
    });
    await _syncProfileIfNeeded(_snapshot);
  }

  Future<void> _rememberNickname(String nickname) async {
    final trimmed = nickname.trim();
    if (trimmed.isEmpty || trimmed == _profileNickname) return;
    final profile = UserProfile(
      nickname: trimmed,
      avatar: _profileAvatar,
      bio: _profileBio,
    );
    await ProfileStore.saveProfile(profile);
    if (!mounted) return;
    setState(() {
      _profileNickname = trimmed;
      _profileNicknameCtrl.text = trimmed;
      _profileSyncedSig = '';
    });
  }

  Future<String?> _ensureProfileNickname() async {
    if (_profileNickname.trim().isNotEmpty) return _profileNickname.trim();
    await _showProfileEditor();
    return _profileNickname.trim().isEmpty ? null : _profileNickname.trim();
  }

  Future<void> _tryAutoEnterPersonal() async {
    if (_autoEnterTried) return;
    _autoEnterTried = true;
    final roomId = ProfileStore.lastPersonalRoomId;
    if (roomId.isEmpty || _busy) return;
    _SavedRoom? room;
    for (final item in _savedRooms) {
      if (item.roomId == roomId) {
        room = item;
        break;
      }
    }
    if (room == null || room.link.isEmpty) return;
    final password = await ProfileStore.personalPassword(roomId);
    if (password == null || password.isEmpty) return;
    await _enterPersonalRoom(room, password);
  }

  Future<void> _enterPersonalRoom(
    _SavedRoom room,
    String password, {
    bool showInvite = false,
  }) async {
    if (_busy) return;
    await _disconnectForSwitch();
    if (!mounted) return;
    final token = await _ensureAccessToken();
    if (token == null || !mounted) return;
    final nick = _profileNickname.trim().isNotEmpty
        ? _profileNickname.trim()
        : (room.nickname.trim().isNotEmpty ? room.nickname.trim() : 'Участник');
    setState(() => _busy = true);
    try {
      final corePassword = '$_personalPasswordMarker$password';
      if (room.role == 'owner') {
        await chatCreateRoom(
          accessToken: token,
          link: room.link,
          nickname: nick,
          password: corePassword,
        );
      } else {
        await chatJoinRoom(
          accessToken: token,
          link: room.link,
          nickname: nick,
          password: corePassword,
        );
      }
      _roomPassword = password;
      _pendingPersonalMode = showInvite ? 'create' : '';
      _pendingPersonalPassword = showInvite ? password : '';
      _pendingPersonalTitle = showInvite ? 'Личный чат' : '';
      _pendingPersonalInvite = showInvite;
      _navTab = 0;
      _minimized = false;
      await _rememberNickname(nick);
      await ProfileStore.setPersonal(roomId: room.roomId, makeLast: true);
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _createPersonalChat() async {
    if (_busy) return;
    final nick = await _ensureProfileNickname();
    if (nick == null || nick.isEmpty || !mounted) return;
    // Не плодим пустые личные чаты: если уже есть созданный ранее и ещё
    // пустой личный чат, открываем его и показываем приглашение.
    _SavedRoom? emptyRoom;
    String? emptyPassword;
    for (final room in _savedRooms) {
      final meta = ProfileStore.personal[room.roomId];
      if (meta == null || room.messages > 0 || room.link.isEmpty) continue;
      if (!ProfileStore.isGenericPersonalTitle(meta.title)) continue;
      final saved = await ProfileStore.personalPassword(room.roomId);
      if (saved != null && saved.isNotEmpty) {
        emptyRoom = room;
        emptyPassword = saved;
        break;
      }
    }
    if (emptyRoom != null && emptyPassword != null) {
      await _enterPersonalRoom(emptyRoom, emptyPassword, showInvite: true);
      return;
    }
    await _disconnectForSwitch();
    if (!mounted) return;
    final token = await _ensureAccessToken();
    if (token == null || !mounted) return;
    final password = _randomPassword();
    setState(() => _busy = true);
    try {
      await chatCreateRoom(
        accessToken: token,
        link: null,
        nickname: nick,
        password: '$_personalPasswordMarker$password',
      );
      _roomPassword = password;
      _pendingPersonalMode = 'create';
      _pendingPersonalPassword = password;
      _pendingPersonalTitle = 'Личный чат';
      _pendingPersonalInvite = true;
      _navTab = 0;
      _minimized = false;
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _handleInviteText(String raw) async {
    final parsed = _parseInviteText(raw);
    if (parsed == null) {
      _showMessage('Не удалось распознать приглашение');
      return;
    }
    final link = parsed.link;
    final password = parsed.password;
    final personal = parsed.personal;
    // Уже есть сохранённый личный чат с этой комнатой — просто открываем его.
    for (final room in _savedRooms) {
      if (room.link == link || roomCodeFromLink(room.link) == roomCodeFromLink(link)) {
        if (ProfileStore.personal.containsKey(room.roomId)) {
          final savedPassword =
              await ProfileStore.personalPassword(room.roomId) ?? password;
          if (savedPassword != null && savedPassword.isNotEmpty) {
            await _enterPersonalRoom(room, savedPassword);
            return;
          }
        }
      }
    }
    if (personal && password != null && password.isNotEmpty) {
      // Тот же собеседник уже есть в личных чатах — не создаём дубликат,
      // а открываем существующий чат.
      final friendNick = (parsed.nickname ?? '').trim();
      if (friendNick.isNotEmpty) {
        final existingId = ProfileStore.personalRoomIdForFriend(title: friendNick);
        if (existingId != null) {
          _SavedRoom? existing;
          for (final room in _savedRooms) {
            if (room.roomId == existingId) {
              existing = room;
              break;
            }
          }
          final savedPassword = await ProfileStore.personalPassword(existingId);
          if (existing != null &&
              existing.link.isNotEmpty &&
              savedPassword != null &&
              savedPassword.isNotEmpty) {
            _showMessage('Личный чат с $friendNick уже есть — открываю его');
            if (_snapshot?.roomId == existing.roomId &&
                _snapshot?.phase != 'idle') {
              setState(() => _minimized = false);
            } else {
              await _enterPersonalRoom(existing, savedPassword);
            }
            return;
          }
        }
      }
      final nick = await _ensureProfileNickname();
      if (nick == null || nick.isEmpty || !mounted) return;
      await _disconnectForSwitch();
      if (!mounted) return;
      final token = await _ensureAccessToken();
      if (token == null || !mounted) return;
      setState(() => _busy = true);
      try {
        await chatJoinRoom(
          accessToken: token,
          link: link,
          nickname: nick,
          password: '$_personalPasswordMarker$password',
        );
        _roomPassword = password;
        _pendingPersonalMode = 'join';
        _pendingPersonalPassword = password;
        _pendingPersonalTitle =
            (parsed.nickname ?? '').trim().isEmpty ? 'Друг' : parsed.nickname!.trim();
        _pendingPersonalInvite = false;
        _navTab = 0;
        _minimized = false;
        await _poll();
      } catch (error) {
        _showMessage(_cleanError(error));
      } finally {
        if (mounted) setState(() => _busy = false);
      }
      return;
    }
    await _joinGroupInvite(link: link, password: password);
  }

  Future<void> _showAddFriendDialog() async {
    final controller = TextEditingController();
    final canScan = Platform.isAndroid || Platform.isIOS;
    final result = await showDialog<String>(
      context: context,
      builder: (ctx) => StatefulBuilder(
        builder: (ctx, setDialogState) => AlertDialog(
          title: const Text('Добавить друга по QR-коду'),
          content: SizedBox(
            width: 400,
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                const Text(
                  'Попросите друга открыть личный чат и показать QR-код '
                  '(кнопка с QR рядом с кодом комнаты). На телефоне можно '
                  'отсканировать код камерой, на компьютере — вставить текст '
                  'приглашения или ссылку.',
                  style: TextStyle(
                    color: VolnaColors.textMuted,
                    fontSize: 12.5,
                    height: 1.4,
                  ),
                ),
                if (canScan) ...[
                  const SizedBox(height: 12),
                  OutlinedButton.icon(
                    onPressed: () async {
                      final scanned = await Navigator.of(ctx).push<String>(
                        MaterialPageRoute(
                          builder: (_) => const _QrScannerPage(),
                        ),
                      );
                      if (scanned != null && scanned.trim().isNotEmpty) {
                        controller.text = scanned.trim();
                        setDialogState(() {});
                      }
                    },
                    icon: const Icon(Icons.qr_code_scanner_rounded, size: 18),
                    label: const Text('Сканировать QR-код камерой'),
                  ),
                ],
                const SizedBox(height: 12),
                TextField(
                  controller: controller,
                  autofocus: !canScan,
                  minLines: 2,
                  maxLines: 5,
                  decoration: const InputDecoration(
                    labelText: 'Текст приглашения или ссылка',
                    hintText: 'Волна — приглашение… / https://vk.com/call/join/…',
                  ),
                ),
              ],
            ),
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.pop(ctx),
              child: const Text('Отмена'),
            ),
            FilledButton(
              onPressed: () => Navigator.pop(ctx, controller.text),
              child: const Text('Добавить'),
            ),
          ],
        ),
      ),
    );
    controller.dispose();
    if (result == null || !mounted) return;
    final text = result.trim();
    if (text.isEmpty) return;
    await _handleInviteText(text);
  }

  Future<void> _finalizePendingPersonal(_Snapshot snap) async {
    if (_pendingPersonalMode.isEmpty) return;
    final roomId = snap.roomId;
    final link = snap.link;
    if (roomId == null || roomId.isEmpty || link == null || link.isEmpty) return;
    final mode = _pendingPersonalMode;
    final password = _pendingPersonalPassword;
    final title = _pendingPersonalTitle;
    final showInvite = _pendingPersonalInvite;
    _pendingPersonalMode = '';
    _pendingPersonalPassword = '';
    _pendingPersonalTitle = '';
    _pendingPersonalInvite = false;
    await ProfileStore.setPersonal(
      roomId: roomId,
      title: title.isEmpty ? 'Личный чат' : title,
      password: password.isEmpty ? null : password,
      makeLast: true,
    );
    if (!mounted) return;
    setState(() {});
    unawaited(_refreshSavedRooms());
    if (mode == 'create' && showInvite) {
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (mounted) unawaited(_showInviteDialog(link, personal: true));
      });
    }
  }

  Future<void> _syncPersonalMeta(_Snapshot snap) async {
    final roomId = snap.roomId;
    if (roomId == null || !ProfileStore.personal.containsKey(roomId)) return;
    _Member? other;
    for (final member in snap.members) {
      if (member.id != snap.memberId) {
        other = member;
        break;
      }
    }
    if (other == null) return;
    final meta = ProfileStore.personal[roomId];
    final nextTitle = other.nickname.trim();
    final nextAvatar = other.avatar ?? '';
    if (_mergingPersonalRoomId == null) {
      final duplicateId = ProfileStore.personalRoomIdForFriend(
        title: nextTitle,
        avatar: nextAvatar,
        exceptRoomId: roomId,
      );
      if (duplicateId != null) {
        _mergingPersonalRoomId = roomId;
        try {
          await _mergeDuplicatePersonal(roomId, duplicateId, nextTitle);
        } finally {
          _mergingPersonalRoomId = null;
        }
        return;
      }
    }
    if (meta != null &&
        nextTitle.isNotEmpty &&
        (meta.title != nextTitle || meta.avatar != nextAvatar)) {
      await ProfileStore.updatePersonalMeta(
        roomId: roomId,
        title: nextTitle,
        avatar: nextAvatar,
      );
      if (mounted) setState(() {});
    }
  }

  /// Оставляет один личный чат с собеседником: сохраняет чат с большей
  /// историей, удаляет дубликат (и у собеседника, если чат активен).
  Future<void> _mergeDuplicatePersonal(
    String currentRoomId,
    String duplicateRoomId,
    String friendTitle,
  ) async {
    int messagesOf(String id) {
      for (final room in _savedRooms) {
        if (room.roomId == id) return room.messages;
      }
      return 0;
    }

    final currentMessages = messagesOf(currentRoomId);
    final duplicateMessages = messagesOf(duplicateRoomId);
    final ids = ProfileStore.personal.keys.toList();
    final currentIndex = ids.indexOf(currentRoomId);
    final duplicateIndex = ids.indexOf(duplicateRoomId);
    final keepCurrent = currentMessages != duplicateMessages
        ? currentMessages > duplicateMessages
        : currentIndex >= 0 &&
            duplicateIndex >= 0 &&
            currentIndex < duplicateIndex;
    final name = friendTitle.trim();
    final label = name.isEmpty ? 'собеседником' : 'с $name';
    if (keepCurrent) {
      try {
        await chatDeleteSaved(roomId: duplicateRoomId);
      } catch (_) {}
      await ProfileStore.removePersonal(duplicateRoomId);
      _showMessage('Удалён дублирующий личный чат $label');
      await _refreshSavedRooms();
      if (mounted) setState(() {});
      return;
    }
    _SavedRoom? existing;
    for (final room in _savedRooms) {
      if (room.roomId == duplicateRoomId) {
        existing = room;
        break;
      }
    }
    final password = await ProfileStore.personalPassword(duplicateRoomId);
    if (existing == null ||
        existing.link.isEmpty ||
        password == null ||
        password.isEmpty) {
      await ProfileStore.removePersonal(duplicateRoomId);
      if (mounted) setState(() {});
      return;
    }
    _showMessage('Личный чат $label уже есть — открываю его');
    try {
      await chatRoomAction(action: 'delete_chat', target: '', flag: false);
    } catch (_) {
      try {
        await chatDisconnect();
        await chatDeleteSaved(roomId: currentRoomId);
      } catch (_) {}
    }
    await ProfileStore.removePersonal(currentRoomId);
    _pendingPersonalMode = '';
    _pendingPersonalPassword = '';
    _pendingPersonalTitle = '';
    _pendingPersonalInvite = false;
    _replyingTo = null;
    _roomPassword = '';
    await _poll();
    await _refreshSavedRooms();
    if (!mounted) return;
    await _enterPersonalRoom(existing, password);
  }

  Future<void> _syncProfileIfNeeded(_Snapshot? snap) async {
    if (snap == null ||
        snap.phase != 'connected' ||
        snap.roomId == null ||
        snap.roomId!.isEmpty ||
        _profileNickname.trim().isEmpty) {
      return;
    }
    final sig = '$_profileNickname|$_profileAvatar|$_profileBio';
    if (_profileSyncedRoomId == snap.roomId && _profileSyncedSig == sig) return;
    _profileSyncedRoomId = snap.roomId!;
    _profileSyncedSig = sig;
    await _silentAction(
      'profile',
      jsonEncode({
        'nickname': _profileNickname,
        'avatar': _profileAvatar,
        'bio': _profileBio,
      }),
      false,
    );
  }

  void _notifyIncoming(_Snapshot snap) {
    if (snap.roomId != _notifyRoomId) {
      _notifyRoomId = snap.roomId ?? '';
      _seenIncomingIds.clear();
      for (final message in snap.messages) {
        if (!message.mine && message.id.isNotEmpty) {
          _seenIncomingIds.add(message.id);
        }
      }
      return;
    }
    var unreadChanged = false;
    for (final message in snap.messages) {
      if (message.mine || message.id.isEmpty) continue;
      if (!_seenIncomingIds.add(message.id)) continue;
      final who = message.nickname.isEmpty ? 'Участник' : message.nickname;
      final preview = _messagePreview(message);
      final hidden = _navTab != 0 || _minimized || !_appResumed;
      if (hidden && snap.roomId != null) {
        _unread[snap.roomId!] = (_unread[snap.roomId!] ?? 0) + 1;
        unreadChanged = true;
      }
      if (_navTab != 0 || _minimized || !_appResumed) {
        if (ProfileStore.backgroundEnabled) {
          unawaited(
            BackgroundService.showNotification(
              title: 'Волна · $who',
              body: preview,
            ).then((shown) {
              if (!shown && mounted && _appResumed) {
                _showMessage('Новое сообщение от $who: $preview');
              }
            }),
          );
        } else if (_appResumed) {
          _showMessage('Новое сообщение от $who: $preview');
        }
      }
    }
    if (unreadChanged && mounted) setState(() {});
  }

  Future<void> _processPendingForward(_Snapshot snap) async {
    final pending = _pendingForward;
    if (pending == null) return;
    if (snap.phase != 'connected' || snap.roomId != pending.roomId) return;
    _pendingForward = null;
    try {
      if (pending.bytes != null && pending.bytes!.isNotEmpty) {
        await chatSendAttachment(
          kind: pending.kind ?? 'file',
          name: pending.name ?? 'file',
          mime: pending.mime ?? 'application/octet-stream',
          data: pending.bytes!,
          durationMs: BigInt.from(pending.durationMs),
        );
      }
      final text = pending.text.trim();
      if (text.isNotEmpty) {
        final forwarded = '${pending.fromNick.isNotEmpty ? 'Переслано от ${pending.fromNick}:\n' : ''}$text';
        await chatSendText(text: forwarded);
      }
      if (mounted) _showMessage('Сообщение переслано');
      await _poll();
    } catch (error) {
      if (mounted) _showMessage(_cleanError(error));
    }
  }

  Future<void> _openSavedRoom(_SavedRoom room) async {
    if (room.link.isEmpty) {
      _showMessage('В сохранённой комнате нет ссылки на звонок');
      return;
    }
    if (_busy) return;
    final snap = _snapshot;
    if (snap != null && snap.phase != 'idle' && snap.phase != 'failed') {
      if (snap.roomId == room.roomId) {
        setState(() => _minimized = false);
        _maybeMarkRead(snap);
        return;
      }
      final confirmed = await showDialog<bool>(
        context: context,
        builder: (ctx) => AlertDialog(
          title: const Text('Переключиться на другой чат?'),
          content: const Text(
            'Текущее подключение к комнате и звонку будет закрыто. '
            'Локальная история текущей комнаты при выходе удаляется — '
            'при возврате её пришлют участники. Личный чат останется '
            'сохранённым и подключится снова при следующем входе.',
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.pop(ctx, false),
              child: const Text('Отмена'),
            ),
            FilledButton(
              onPressed: () => Navigator.pop(ctx, true),
              child: const Text('Переключиться'),
            ),
          ],
        ),
      );
      if (confirmed != true || !mounted) return;
      try {
        await chatDisconnect();
      } catch (error) {
        _showMessage(_cleanError(error));
        return;
      }
      _minimized = false;
      _roomPassword = '';
      _replyingTo = null;
      _stopTyping();
      await _poll();
      await _refreshSavedRooms();
    }
    if (ProfileStore.personal.containsKey(room.roomId)) {
      final password = await ProfileStore.personalPassword(room.roomId);
      if (password == null || password.isEmpty) {
        _showMessage('Не удалось открыть сохранённый пароль личного чата');
        return;
      }
      await _enterPersonalRoom(room, password);
      return;
    }
    final nick = await _ensureProfileNickname();
    if (nick == null || nick.isEmpty || !mounted) return;
    final pass = TextEditingController();
    final result = await showDialog<String>(
      context: context,
      builder: (ctx) {
        void submit() => Navigator.pop(ctx, pass.text);
        return AlertDialog(
          title: const Text('Вернуться в комнату'),
          content: SizedBox(
            width: 380,
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  'Код: ${roomCodeFromLink(room.link)}',
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    color: VolnaColors.text,
                    fontSize: 13,
                    fontWeight: FontWeight.w700,
                  ),
                ),
                const SizedBox(height: 4),
                Text(
                  room.link,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    color: VolnaColors.textMuted,
                    fontSize: 11.5,
                  ),
                ),
                const SizedBox(height: 10),
                Text(
                  room.role == 'owner'
                      ? 'Вы владелец этой комнаты. Введите пароль, чтобы вернуться и снова принимать участников.'
                      : 'Вы участник этой комнаты. Введите пароль, чтобы снова отправить заявку на вход.',
                  style: const TextStyle(
                    color: VolnaColors.textMuted,
                    fontSize: 12,
                    height: 1.4,
                  ),
                ),
                const SizedBox(height: 14),
                TextField(
                  controller: pass,
                  autofocus: true,
                  obscureText: true,
                  onSubmitted: (_) => submit(),
                  decoration: const InputDecoration(
                    labelText: 'Пароль комнаты',
                    hintText: 'Введите пароль комнаты',
                  ),
                ),
              ],
            ),
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.pop(ctx),
              child: const Text('Отмена'),
            ),
            FilledButton(
              onPressed: submit,
              child: const Text('Войти'),
            ),
          ],
        );
      },
    );
    pass.dispose();
    if (result == null || !mounted) return;
    if (result.isNotEmpty && result.length < 4) {
      _showMessage('Пароль должен быть не короче 4 символов или пустым');
      return;
    }
    final token = await _ensureAccessToken();
    if (token == null || !mounted) return;
    setState(() => _busy = true);
    try {
      if (room.role == 'owner') {
        await chatCreateRoom(
          accessToken: token,
          link: room.link,
          nickname: nick,
          password: result,
        );
      } else {
        await chatJoinRoom(
          accessToken: token,
          link: room.link,
          nickname: nick,
          password: result,
        );
      }
      _roomPassword = result;
      _navTab = 0;
      _minimized = false;
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _deleteSavedRoom(_SavedRoom room) async {
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Удалить сохранённую комнату?'),
        content: const Text(
          'Комната и её зашифрованная история будут удалены с устройства без '
          'возможности восстановления. Чтобы просто выйти из комнаты, '
          'используйте кнопку «Выйти» внутри неё.',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx, false),
            child: const Text('Отмена'),
          ),
          FilledButton(
            style: FilledButton.styleFrom(
              backgroundColor: VolnaColors.coral,
              foregroundColor: const Color(0xFF1C0509),
            ),
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('Удалить'),
          ),
        ],
      ),
    );
    if (confirmed != true || !mounted) return;
    final active = _snapshot != null &&
        _snapshot!.phase != 'idle' &&
        _snapshot!.phase != 'failed' &&
        _snapshot!.roomId == room.roomId;
    try {
      if (active) {
        if (ProfileStore.personal.containsKey(room.roomId) ||
            room.role == 'owner') {
          // Удаляем чат для всех: собеседник/участники получат ChatDeleted
          // и их сохранённая копия тоже удалится.
          await chatRoomAction(action: 'delete_chat', target: '', flag: false);
        } else {
          await chatDisconnect();
          await chatDeleteSaved(roomId: room.roomId);
        }
      } else {
        await chatDeleteSaved(roomId: room.roomId);
      }
      await ProfileStore.removePersonal(room.roomId);
    } catch (error) {
      _showMessage(_cleanError(error));
    }
    _minimized = false;
    _roomPassword = '';
    await _poll();
    await _refreshSavedRooms();
  }

  Future<void> _copyValue(String value, String notice) async {
    await Clipboard.setData(ClipboardData(text: value));
    _showMessage(notice);
  }

  String _inviteText(
    String link,
    String code,
    bool includePassword, {
    bool personal = false,
  }) {
    final lines = <String>[
      if (personal)
        'Волна — приглашение в личный чат'
      else
        'Волна — приглашение в комнату',
      'Ссылка: $link',
      'Код комнаты: $code',
    ];
    if (personal) {
      lines.add('Тип: личный чат');
      final nick = _profileNickname.trim().isNotEmpty
          ? _profileNickname.trim()
          : (_snapshot?.nickname ?? '').trim();
      if (nick.isNotEmpty) lines.add('Ник: $nick');
    }
    if (includePassword && _roomPassword.isNotEmpty) {
      lines.add('Пароль: $_roomPassword');
    }
    lines.add(
      personal
          ? 'Откройте «Волну» → «Добавить друга по QR-коду» и вставьте это приглашение.'
          : 'Откройте «Волну», нажмите «Войти» и укажите ссылку или код, ник, а также пароль, если он задан.',
    );
    return lines.join('\n');
  }

  Future<void> _showInviteDialog(String link, {bool? personal}) async {
    final code = roomCodeFromLink(link);
    final roomId = _snapshot?.roomId;
    final isPersonal = personal ??
        (roomId != null && ProfileStore.personal.containsKey(roomId));
    var includePassword = isPersonal && _roomPassword.isNotEmpty;
    await showDialog<void>(
      context: context,
      builder: (ctx) => StatefulBuilder(
        builder: (ctx, setDialogState) {
          final text = _inviteText(
            link,
            code,
            includePassword,
            personal: isPersonal,
          );
          return AlertDialog(
            title: Text(
              isPersonal ? 'Приглашение в личный чат' : 'Приглашение в комнату',
            ),
            content: SizedBox(
              width: 360,
              child: SingleChildScrollView(
                child: Column(
                  mainAxisSize: MainAxisSize.min,
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                    Center(
                      child: Container(
                        padding: const EdgeInsets.all(10),
                        decoration: BoxDecoration(
                          color: Colors.white,
                          borderRadius: BorderRadius.circular(16),
                        ),
                        child: QrImageView(
                          data: text,
                          version: QrVersions.auto,
                          size: 210,
                          backgroundColor: Colors.white,
                          eyeStyle: const QrEyeStyle(
                            eyeShape: QrEyeShape.square,
                            color: Color(0xFF0B1B22),
                          ),
                          dataModuleStyle: const QrDataModuleStyle(
                            dataModuleShape: QrDataModuleShape.square,
                            color: Color(0xFF0B1B22),
                          ),
                        ),
                      ),
                    ),
                    const SizedBox(height: 12),
                    SelectableText(
                      text,
                      style: const TextStyle(
                        color: VolnaColors.text,
                        fontSize: 12,
                        height: 1.4,
                      ),
                    ),
                    if (_roomPassword.isNotEmpty)
                      CheckboxListTile(
                        value: includePassword,
                        contentPadding: EdgeInsets.zero,
                        dense: true,
                        controlAffinity: ListTileControlAffinity.leading,
                        onChanged: (value) => setDialogState(
                          () => includePassword = value ?? false,
                        ),
                      title: const Text(
                        'Добавить пароль в приглашение',
                        style: TextStyle(fontSize: 12.5),
                      ),
                      subtitle: Text(
                        isPersonal
                            ? 'Для личного чата пароль нужен другу, чтобы сразу '
                                'подключиться к этому же звонку. Передавайте '
                                'приглашение только тем, кому доверяете.'
                            : 'QR-код и текст будут содержать пароль — передавайте '
                                'приглашение только тем, кому доверяете.',
                        style: const TextStyle(fontSize: 11),
                      ),
                    ),
                  ],
                ),
              ),
            ),
            actions: [
              TextButton(
                onPressed: () => Navigator.pop(ctx),
                child: const Text('Закрыть'),
              ),
              FilledButton.icon(
                onPressed: () async {
                  await Clipboard.setData(ClipboardData(text: text));
                  if (ctx.mounted) Navigator.pop(ctx);
                  _showMessage('Приглашение скопировано');
                },
                icon: const Icon(Icons.copy_rounded, size: 16),
                label: const Text('Скопировать'),
              ),
            ],
          );
        },
      ),
    );
  }

  void _showMessage(String text) {
    if (!mounted) return;
    final messenger = ScaffoldMessenger.maybeOf(context);
    if (messenger == null) return;
    messenger.hideCurrentSnackBar();
    messenger.showSnackBar(SnackBar(content: Text(text)));
  }

  // -------------------------------------------------------------------------
  // Каркас
  // -------------------------------------------------------------------------

  /// Ниже этой ширины интерфейс переключается на одноколоночную
  /// мобильную раскладку (телефоны, узкие окна, iPhone в портрете).
  static const double _compactBreakpoint = 900;

  @override
  Widget build(BuildContext context) {
    final snap = _snapshot;
    final main = SafeArea(
      child: LayoutBuilder(
        builder: (context, constraints) {
          final compact = constraints.maxWidth < _compactBreakpoint;
          final padding = compact
              ? const EdgeInsets.fromLTRB(12, 10, 12, 10)
              : const EdgeInsets.fromLTRB(22, 16, 22, 22);
          return _buildBody(snap, compact, padding);
        },
      ),
    );
    if (!_callController.inCall && !_groupCall.inCall) return main;
    return Stack(
      children: [
        main,
        if (_callController.inCall)
          Positioned.fill(
            child: _CallOverlay(
              controller: _callController,
              snapshot: snap,
            ),
          )
        else if (_groupCall.inCall)
          Positioned.fill(
            child: _GroupCallOverlay(
              controller: _groupCall,
              snapshot: snap,
            ),
          ),
      ],
    );
  }

  Widget _buildBody(_Snapshot? snap, bool compact, EdgeInsets padding) {
    if (_rustFailed) {
      final notice = VolnaNotice(
        icon: Icons.waves_rounded,
        color: VolnaColors.coral,
        title: 'Не удалось запустить ядро «Волны»',
        text: _bootError.isEmpty
            ? 'Перезапустите приложение. Если ошибка повторяется, проверьте журнал.'
            : 'Ошибка: $_bootError',
        action: FilledButton.icon(
          onPressed: _retryBoot,
          icon: const Icon(Icons.refresh_rounded, size: 18),
          label: const Text('Повторить'),
        ),
      );
      return Padding(
        padding: padding,
        child: compact
            ? SingleChildScrollView(
                padding: const EdgeInsets.symmetric(vertical: 8),
                child: notice,
              )
            : notice,
      );
    }
    if (!_rustReady || snap == null) {
      return const Center(child: CircularProgressIndicator());
    }
    final body = switch (_navTab) {
      1 => _buildProfileTab(compact),
      2 => _buildSettingsTab(compact),
      _ => (snap.phase != 'idle' && !_minimized)
          ? _buildSession(snap, compact)
          : _buildChatsTab(compact, snap.phase == 'idle' ? null : snap),
    };
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Expanded(
          child: Padding(
            padding: EdgeInsets.fromLTRB(
              padding.left,
              padding.top,
              padding.right,
              0,
            ),
            child: AnimatedSwitcher(
              duration: const Duration(milliseconds: 190),
              switchInCurve: Curves.easeOutCubic,
              switchOutCurve: Curves.easeInCubic,
              transitionBuilder: (child, animation) => FadeTransition(
                opacity: animation,
                child: SlideTransition(
                  position: Tween<Offset>(
                    begin: const Offset(0.02, 0),
                    end: Offset.zero,
                  ).animate(animation),
                  child: child,
                ),
              ),
              child: KeyedSubtree(
                key: ValueKey('$_navTab-${snap.roomId ?? ''}-$_minimized'),
                child: body,
              ),
            ),
          ),
        ),
        _bottomNav(),
      ],
    );
  }

  bool _isPersonalRoom(String? roomId) =>
      roomId != null && ProfileStore.personal.containsKey(roomId);

  _Member? _otherMember(_Snapshot snap) {
    for (final member in snap.members) {
      if (member.id != snap.memberId) return member;
    }
    return null;
  }

  String _personalTitle(_Snapshot snap, _Member? other) {
    final meta = snap.roomId == null ? null : ProfileStore.personal[snap.roomId];
    if (other != null && other.nickname.trim().isNotEmpty) {
      return other.nickname.trim();
    }
    if (meta != null && meta.title.trim().isNotEmpty) return meta.title.trim();
    return 'Личный чат';
  }

  // -------------------------------------------------------------------------
  // Лобби / нижнее меню: Чаты · Профиль · Настройки
  // -------------------------------------------------------------------------

  Widget _bottomNav() {
    final totalUnread = _unread.values.fold<int>(0, (sum, value) => sum + value);
    final row = Row(
      children: [
        Expanded(
          child: _navItem(
            0,
            Icons.chat_bubble_rounded,
            'Чаты',
            badge: totalUnread,
          ),
        ),
        Expanded(
          child: _navItem(1, Icons.person_rounded, 'Профиль'),
        ),
        Expanded(
          child: _navItem(2, Icons.settings_rounded, 'Настройки'),
        ),
      ],
    );
    if (volnaLiquidGlass) {
      return Padding(
        padding: const EdgeInsets.fromLTRB(14, 6, 14, 10),
        child: VolnaGlass(
          padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 4),
          radius: 32,
          blur: 30,
          child: row,
        ),
      );
    }
    return Container(
      padding: const EdgeInsets.fromLTRB(8, 5, 8, 6),
      decoration: BoxDecoration(
        color: VolnaColors.surface.withValues(alpha: 0.96),
        border: Border(
          top: BorderSide(color: VolnaColors.strokeSoft.withValues(alpha: 0.7)),
        ),
      ),
      child: row,
    );
  }

  Widget _navItem(int index, IconData icon, String label, {int badge = 0}) {
    final selected = _navTab == index;
    final radius = BorderRadius.circular(volnaLiquidGlass ? 26 : 15);
    return Material(
      color: Colors.transparent,
      borderRadius: radius,
      child: InkWell(
        borderRadius: radius,
        onTap: () {
          setState(() => _navTab = index);
          if (index == 0 && _snapshot != null) {
            if (!_minimized) _maybeMarkRead(_snapshot!);
          } else if (index != 0) {
            _stopTyping();
          }
        },
        child: Container(
          padding: const EdgeInsets.symmetric(vertical: 8, horizontal: 6),
          decoration: BoxDecoration(
            borderRadius: radius,
            color: selected
                ? (volnaLiquidGlass
                    ? Colors.white.withValues(alpha: 0.16)
                    : VolnaColors.aqua.withValues(alpha: 0.14))
                : Colors.transparent,
            border: volnaLiquidGlass
                ? Border.all(
                    color: selected
                        ? Colors.white.withValues(alpha: 0.26)
                        : Colors.transparent,
                  )
                : null,
            boxShadow: volnaLiquidGlass && selected
                ? [
                    BoxShadow(
                      color: VolnaColors.aqua.withValues(alpha: 0.18),
                      blurRadius: 16,
                      spreadRadius: -4,
                    ),
                  ]
                : null,
          ),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              Stack(
                clipBehavior: Clip.none,
                children: [
                  Icon(
                    icon,
                    size: 22,
                    color: selected
                        ? (volnaLiquidGlass
                            ? VolnaColors.aquaBright
                            : VolnaColors.aqua)
                        : VolnaColors.textFaint,
                  ),
                  if (badge > 0)
                    Positioned(
                      right: -9,
                      top: -5,
                      child: Container(
                        padding: const EdgeInsets.symmetric(
                          horizontal: 5,
                          vertical: 1,
                        ),
                        constraints: const BoxConstraints(minWidth: 16),
                        decoration: BoxDecoration(
                          color: VolnaColors.coral,
                          borderRadius: BorderRadius.circular(10),
                        ),
                        alignment: Alignment.center,
                        child: Text(
                          badge > 99 ? '99+' : '$badge',
                          style: const TextStyle(
                            color: Color(0xFF1C0509),
                            fontSize: 9.5,
                            fontWeight: FontWeight.w800,
                          ),
                        ),
                      ),
                    ),
                ],
              ),
              const SizedBox(height: 2),
              Text(
                label,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: TextStyle(
                  fontSize: 11,
                  fontWeight: selected ? FontWeight.w800 : FontWeight.w600,
                  color: selected ? VolnaColors.text : VolnaColors.textMuted,
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _buildChatsTab(bool compact, _Snapshot? activeSnap) {
    return Center(
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 760),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            _pageHeader('Чаты', showProfile: true, showAdd: true),
            const SizedBox(height: 8),
            _chatSearchField(),
            const SizedBox(height: 8),
            Expanded(child: _savedPanel()),
          ],
        ),
      ),
    );
  }

  Widget _buildProfileTab(bool compact) {
    final initial = _profileNickname.trim().isEmpty
        ? '?'
        : _profileNickname.trim().substring(0, 1).toUpperCase();
    return Center(
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 640),
        child: SingleChildScrollView(
          padding: const EdgeInsets.only(bottom: 10),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              _pageHeader('Профиль'),
              const SizedBox(height: 8),
              VolnaCard(
                padding: const EdgeInsets.all(18),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                    Row(
                      children: [
                        _AvatarView(
                          avatar: _profileAvatar,
                          initial: initial,
                          color: VolnaColors.aqua,
                          size: 72,
                        ),
                        const SizedBox(width: 16),
                        Expanded(
                          child: Column(
                            crossAxisAlignment: CrossAxisAlignment.start,
                            children: [
                              const Text(
                                'Профиль',
                                style: TextStyle(
                                  fontSize: 18,
                                  fontWeight: FontWeight.w800,
                                  color: VolnaColors.text,
                                ),
                              ),
                              const SizedBox(height: 4),
                              const Text(
                                'Ник и аватар автоматически используются во всех '
                                'личных и групповых чатах.',
                                style: TextStyle(
                                  fontSize: 12,
                                  color: VolnaColors.textMuted,
                                  height: 1.4,
                                ),
                              ),
                              const SizedBox(height: 10),
                              Wrap(
                                spacing: 8,
                                runSpacing: 6,
                                children: [
                                  OutlinedButton.icon(
                                    onPressed: () async {
                                      final picked = await _pickAvatarBase64();
                                      if (picked == null || !mounted) return;
                                      final nick = _profileNicknameCtrl.text.trim();
                                      if (nick.isNotEmpty) {
                                        await _saveProfile(nick, picked);
                                      } else {
                                        setState(() => _profileAvatar = picked);
                                      }
                                    },
                                    icon: const Icon(
                                      Icons.photo_camera_rounded,
                                      size: 17,
                                    ),
                                    label: const Text('Сменить аватар'),
                                  ),
                                  if (_profileAvatar.isNotEmpty)
                                    IconButton(
                                      tooltip: 'Убрать аватар',
                                      onPressed: () async {
                                        final nick = _profileNicknameCtrl.text.trim();
                                        if (nick.isNotEmpty) {
                                          await _saveProfile(nick, '');
                                        } else {
                                          setState(() => _profileAvatar = '');
                                        }
                                      },
                                      icon: const Icon(
                                        Icons.delete_outline_rounded,
                                        color: VolnaColors.coral,
                                      ),
                                    ),
                                ],
                              ),
                            ],
                          ),
                        ),
                      ],
                    ),
                    const SizedBox(height: 18),
                    TextField(
                      controller: _profileNicknameCtrl,
                      maxLength: 32,
                      textInputAction: TextInputAction.next,
                      onChanged: (_) => setState(() {}),
                      decoration: const InputDecoration(
                        labelText: 'Ник',
                        hintText: 'Например, Алексей',
                        counterText: '',
                      ),
                    ),
                    const SizedBox(height: 10),
                    TextField(
                      controller: _profileBioCtrl,
                      maxLength: 200,
                      minLines: 2,
                      maxLines: 4,
                      onChanged: (_) => setState(() {}),
                      decoration: const InputDecoration(
                        labelText: 'Описание профиля',
                        hintText: 'Немного о себе — видно собеседникам',
                      ),
                    ),
                    const SizedBox(height: 6),
                    const Text(
                      'Ник, аватар и описание вводятся только здесь. В комнатах '
                      'и личных чатах они подставляются автоматически.',
                      style: TextStyle(
                        fontSize: 11.5,
                        color: VolnaColors.textFaint,
                        height: 1.35,
                      ),
                    ),
                    const SizedBox(height: 14),
                    Align(
                      alignment: Alignment.centerRight,
                      child: FilledButton.icon(
                        onPressed: () async {
                          final nick = _profileNicknameCtrl.text.trim();
                          if (nick.isEmpty) {
                            _showMessage('Введите ник в профиле');
                            return;
                          }
                          await _saveProfile(
                            nick,
                            _profileAvatar,
                            bio: _profileBioCtrl.text.trim(),
                          );
                          if (mounted) _showMessage('Профиль сохранён');
                        },
                        icon: const Icon(Icons.save_rounded, size: 18),
                        label: const Text('Сохранить профиль'),
                      ),
                    ),
                  ],
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _buildSettingsTab(bool compact) {
    return Center(
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 760),
        child: SingleChildScrollView(
          padding: const EdgeInsets.only(bottom: 12),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              _pageHeader('Настройки'),
              const SizedBox(height: 8),
              _accessCard(),
              const SizedBox(height: 12),
              _backgroundSettingCard(),
              const SizedBox(height: 12),
              _infoCard(),
              const SizedBox(height: 12),
              _howItWorks(),
            ],
          ),
        ),
      ),
    );
  }

  Widget _backgroundSettingCard() {
    final platformNote = Platform.isAndroid
        ? 'Android: приложение работает в фоне через постоянное '
            'уведомление-индикатор; новые сообщения приходят как '
            'системные уведомления.'
        : Platform.isIOS
            ? 'iOS: фон ограничен системой — приложение остаётся на связи, '
                'пока запущено или некоторое время после сворачивания; '
                'уведомления приходят локально.'
            : 'Windows: системные уведомления Windows приходят, пока '
                'приложение запущено (в том числе со свёрнутым чатом).';
    return VolnaCard(
      padding: const EdgeInsets.fromLTRB(14, 12, 10, 12),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Row(
            children: [
              const Icon(
                Icons.notifications_active_rounded,
                size: 19,
                color: VolnaColors.aqua,
              ),
              const SizedBox(width: 9),
              const Expanded(
                child: Text(
                  'Уведомления и работа в фоне',
                  style: TextStyle(
                    fontSize: 14,
                    fontWeight: FontWeight.w800,
                    color: VolnaColors.text,
                  ),
                ),
              ),
              Switch.adaptive(
                value: ProfileStore.backgroundEnabled,
                activeThumbColor: VolnaColors.aquaBright,
                activeTrackColor: VolnaColors.aquaDeep,
                onChanged: (value) async {
                  await ProfileStore.setBackgroundSettings(
                    enabled: value,
                    promptShown: true,
                  );
                  await _activateBackground(requestPermission: value);
                  if (mounted) setState(() {});
                },
              ),
            ],
          ),
          const SizedBox(height: 4),
          Text(
            platformNote,
            style: const TextStyle(
              fontSize: 12,
              color: VolnaColors.textMuted,
              height: 1.4,
            ),
          ),
          const SizedBox(height: 6),
          const Text(
            'Разрешение на уведомления запрашивается системой; без него '
            'новые сообщения в фоне не показываются. Отключить фоновую '
            'работу можно этим переключателем.',
            style: TextStyle(
              fontSize: 11.5,
              color: VolnaColors.textFaint,
              height: 1.35,
            ),
          ),
        ],
      ),
    );
  }

  Widget _infoCard() {
    return const VolnaCard(
      padding: EdgeInsets.all(16),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(
            'О приложении и данных',
            style: TextStyle(
              fontSize: 14,
              fontWeight: FontWeight.w800,
              color: VolnaColors.text,
            ),
          ),
          SizedBox(height: 8),
          Text(
            '«Волна» — защищённый мессенджер поверх TURN-серверов VK-звонков. '
            'Сообщения, вложения и голосовые шифруются на устройстве '
            'AES-256-GCM; ключ комнаты передаётся новым участникам в конверте '
            'X25519 + AES-GCM. VK и ретрансляторы видят только зашифрованные '
            'пакеты.\n\n'
            'Личные чаты и комнаты сохраняются на устройстве в зашифрованном '
            'виде; пароль личного чата хранится в системном защищённом '
            'хранилище. При выходе локальная история удаляется и при '
            'повторном входе приходит от участников.',
            style: TextStyle(
              fontSize: 12,
              color: VolnaColors.textMuted,
              height: 1.45,
            ),
          ),
        ],
      ),
    );
  }

  Widget _chatSearchField() {
    final query = _chatSearchCtrl.text.trim();
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 12),
      decoration: BoxDecoration(
        color: volnaLiquidGlass
            ? Colors.white.withValues(alpha: 0.10)
            : VolnaColors.surfaceHigh.withValues(alpha: 0.6),
        borderRadius: BorderRadius.circular(16),
        border: Border.all(
          color: volnaLiquidGlass
              ? Colors.white.withValues(alpha: 0.2)
              : VolnaColors.strokeSoft,
        ),
      ),
      child: Row(
        children: [
          const Icon(Icons.search_rounded, size: 19, color: VolnaColors.textFaint),
          const SizedBox(width: 8),
          Expanded(
            child: TextField(
              controller: _chatSearchCtrl,
              onChanged: (_) => setState(() {}),
              style: const TextStyle(fontSize: 13.5),
              decoration: const InputDecoration(
                hintText: 'Поиск по чатам и группам',
                filled: false,
                isDense: true,
                border: InputBorder.none,
                enabledBorder: InputBorder.none,
                focusedBorder: InputBorder.none,
                disabledBorder: InputBorder.none,
                contentPadding: EdgeInsets.symmetric(vertical: 11),
              ),
            ),
          ),
          if (query.isNotEmpty)
            IconButton(
              tooltip: 'Очистить',
              visualDensity: VisualDensity.compact,
              padding: EdgeInsets.zero,
              onPressed: () {
                _chatSearchCtrl.clear();
                setState(() {});
              },
              icon: const Icon(
                Icons.close_rounded,
                size: 17,
                color: VolnaColors.textMuted,
              ),
            ),
        ],
      ),
    );
  }

  Widget _pageHeader(
    String title, {
    bool showProfile = false,
    bool showAdd = false,
  }) {
    return Padding(
      padding: const EdgeInsets.fromLTRB(4, 2, 2, 2),
      child: Row(
        children: [
          Expanded(
            child: Text(
              title,
              style: const TextStyle(
                fontSize: 27,
                fontWeight: FontWeight.w800,
                letterSpacing: -0.4,
                color: VolnaColors.text,
                height: 1.1,
              ),
            ),
          ),
          if (showAdd)
            IconButton(
              tooltip: 'Новый чат или группа',
              onPressed: _showAddMenu,
              icon: const Icon(
                Icons.add_circle_outline_rounded,
                size: 25,
                color: VolnaColors.aqua,
              ),
            ),
          if (showProfile)
            InkWell(
              borderRadius: BorderRadius.circular(24),
              onTap: () => setState(() => _navTab = 1),
              child: Padding(
                padding: const EdgeInsets.all(3),
                child: _AvatarView(
                  avatar: _profileAvatar,
                  initial: (_profileNickname.trim().isEmpty
                          ? '?'
                          : _profileNickname.trim().substring(0, 1))
                      .toUpperCase(),
                  color: VolnaColors.aqua,
                  size: 38,
                ),
              ),
            ),
        ],
      ),
    );
  }

  Widget _accessCard() {
    final color = _useVkLogin ? VolnaColors.amber : VolnaColors.aqua;
    return VolnaCard(
      padding: const EdgeInsets.all(14),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Row(
            children: [
              Container(
                width: 34,
                height: 34,
                decoration: BoxDecoration(
                  shape: BoxShape.circle,
                  color: color.withValues(alpha: 0.13),
                  border: Border.all(color: color.withValues(alpha: 0.35)),
                ),
                child: Icon(
                  _useVkLogin
                      ? Icons.account_circle_rounded
                      : Icons.shield_rounded,
                  size: 18,
                  color: color,
                ),
              ),
              const SizedBox(width: 10),
              Expanded(
                child: Text(
                  _useVkLogin ? 'С входом в VK' : 'Без входа в VK',
                  style: TextStyle(
                    fontWeight: FontWeight.w800,
                    fontSize: 14,
                    color: color,
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 10),
          Row(
            children: [
              Expanded(
                child: _accessModeButton(
                  useVk: false,
                  icon: Icons.shield_rounded,
                  label: 'Без входа в VK',
                ),
              ),
              const SizedBox(width: 8),
              Expanded(
                child: _accessModeButton(
                  useVk: true,
                  icon: Icons.account_circle_rounded,
                  label: 'С входом в VK',
                ),
              ),
            ],
          ),
          const SizedBox(height: 10),
          if (_useVkLogin) ...[
            Row(
              children: [
                Expanded(
                  child: Text(
                    _vkLoggedIn ? 'VK подключён' : 'Вход в VK не выполнен',
                    style: TextStyle(
                      color: _vkLoggedIn
                          ? VolnaColors.aqua
                          : VolnaColors.amber,
                      fontSize: 12.5,
                      fontWeight: FontWeight.w700,
                    ),
                  ),
                ),
                if (_vkBusy)
                  const SizedBox(
                    width: 20,
                    height: 20,
                    child: CircularProgressIndicator(strokeWidth: 2.2),
                  )
                else if (_vkLoggedIn)
                  TextButton.icon(
                    onPressed: _logoutVk,
                    style: TextButton.styleFrom(
                      foregroundColor: VolnaColors.textMuted,
                      padding: const EdgeInsets.symmetric(horizontal: 8),
                      minimumSize: Size.zero,
                      tapTargetSize: MaterialTapTargetSize.shrinkWrap,
                    ),
                    icon: const Icon(Icons.logout_rounded, size: 15),
                    label: const Text(
                      'Выйти',
                      style: TextStyle(fontSize: 12.5),
                    ),
                  )
                else
                  FilledButton(
                    onPressed: _loginVk,
                    style: FilledButton.styleFrom(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 12,
                        vertical: 9,
                      ),
                      minimumSize: Size.zero,
                      tapTargetSize: MaterialTapTargetSize.shrinkWrap,
                      textStyle: const TextStyle(
                        fontSize: 12.5,
                        fontWeight: FontWeight.w800,
                      ),
                    ),
                    child: const Text('Войти в VK'),
                  ),
              ],
            ),
            const SizedBox(height: 8),
            const Text(
              'Звонок идёт через ваш аккаунт VK. Пароль комнаты в VK не '
              'передаётся.',
              style: TextStyle(
                color: VolnaColors.textMuted,
                fontSize: 12,
                height: 1.4,
              ),
            ),
          ] else
            const Text(
              'Гостевой доступ VK Teams: аккаунт VK, логин и пароль не нужны. '
              'Пароль комнаты в VK не передаётся.',
              style: TextStyle(
                color: VolnaColors.textMuted,
                fontSize: 12,
                height: 1.4,
              ),
            ),
        ],
      ),
    );
  }

  Widget _accessModeButton({
    required bool useVk,
    required IconData icon,
    required String label,
  }) {
    final selected = _useVkLogin == useVk;
    final color = useVk ? VolnaColors.amber : VolnaColors.aqua;
    final radius = BorderRadius.circular(12);
    return Material(
      color: Colors.transparent,
      borderRadius: radius,
      child: InkWell(
        borderRadius: radius,
        onTap: _busy || _vkBusy
            ? null
            : () => setState(() => _useVkLogin = useVk),
        child: AnimatedContainer(
          duration: const Duration(milliseconds: 160),
          padding: const EdgeInsets.symmetric(vertical: 10, horizontal: 8),
          decoration: BoxDecoration(
            borderRadius: radius,
            color: selected
                ? color.withValues(alpha: 0.16)
                : VolnaColors.bgDeep.withValues(alpha: 0.45),
            border: Border.all(
              color: selected
                  ? color.withValues(alpha: 0.55)
                  : VolnaColors.strokeSoft,
            ),
          ),
          child: Row(
            mainAxisAlignment: MainAxisAlignment.center,
            children: [
              Icon(
                icon,
                size: 16,
                color: selected ? color : VolnaColors.textFaint,
              ),
              const SizedBox(width: 6),
              Flexible(
                child: Text(
                  label,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: TextStyle(
                    fontSize: 12,
                    fontWeight: FontWeight.w700,
                    color: selected ? VolnaColors.text : VolnaColors.textMuted,
                  ),
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _savedPanel() {
    final personalRooms = _savedRooms
        .where((room) => ProfileStore.personal.containsKey(room.roomId))
        .toList();
    final groupRooms = _savedRooms
        .where((room) => !ProfileStore.personal.containsKey(room.roomId))
        .toList();
    final query = _chatSearchCtrl.text.trim().toLowerCase();
    final visible = (_savedTab == 0 ? personalRooms : groupRooms)
        .where((room) {
          if (query.isEmpty) return true;
          final meta = ProfileStore.personal[room.roomId];
          final haystack = [
            meta?.title ?? '',
            room.nickname,
            room.link,
            roomCodeFromLink(room.link),
            room.role,
          ].join(' ').toLowerCase();
          return haystack.contains(query);
        })
        .toList();
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Padding(
          padding: const EdgeInsets.symmetric(horizontal: 2),
          child: Row(
            children: [
              Expanded(
                child: _savedTabButton(
                  index: 0,
                  icon: Icons.person_rounded,
                  label: 'Личные',
                  count: personalRooms.length,
                ),
              ),
              const SizedBox(width: 8),
              Expanded(
                child: _savedTabButton(
                  index: 1,
                  icon: Icons.groups_rounded,
                  label: 'Группы',
                  count: groupRooms.length,
                ),
              ),
            ],
          ),
        ),
        const SizedBox(height: 4),
        Expanded(
          child: _savedLoading
              ? const Center(child: CircularProgressIndicator())
              : visible.isEmpty
                  ? Center(
                      child: Padding(
                        padding: const EdgeInsets.all(20),
                        child: Column(
                          mainAxisSize: MainAxisSize.min,
                          children: [
                            Icon(
                              _savedTab == 0
                                  ? Icons.forum_outlined
                                  : Icons.groups_outlined,
                              size: 48,
                              color: VolnaColors.textFaint,
                            ),
                            const SizedBox(height: 12),
                            Text(
                              _savedTab == 0
                                  ? 'Личных чатов пока нет'
                                  : 'Групповых чатов пока нет',
                              style: const TextStyle(
                                color: VolnaColors.text,
                                fontSize: 16,
                                fontWeight: FontWeight.w700,
                              ),
                            ),
                            const SizedBox(height: 6),
                            Text(
                              _savedTab == 0
                                  ? 'Создайте личный чат и покажите другу '
                                      'QR-код — звонок и чат останутся общими.'
                                  : 'Создайте группу или войдите по '
                                      'приглашению.',
                              textAlign: TextAlign.center,
                              style: const TextStyle(
                                color: VolnaColors.textMuted,
                                fontSize: 12.5,
                                height: 1.4,
                              ),
                            ),
                            const SizedBox(height: 14),
                            FilledButton.icon(
                              onPressed: _busy
                                  ? null
                                  : (_savedTab == 0
                                      ? _createPersonalChat
                                      : _showCreateGroupDialog),
                              icon: const Icon(Icons.add_rounded, size: 18),
                              label: Text(
                                _savedTab == 0
                                    ? 'Новый личный чат'
                                    : 'Создать группу',
                              ),
                            ),
                            const SizedBox(height: 4),
                            TextButton.icon(
                              onPressed: _busy ? null : _showAddFriendDialog,
                              icon: const Icon(
                                Icons.qr_code_scanner_rounded,
                                size: 17,
                              ),
                              label: const Text('Войти по приглашению / QR'),
                            ),
                          ],
                        ),
                      ),
                    )
                  : ListView.builder(
                      padding: const EdgeInsets.only(bottom: 12),
                      itemCount: visible.length,
                      itemBuilder: (_, index) => _savedTile(visible[index]),
                    ),
        ),
      ],
    );
  }

  Widget _savedTabButton({
    required int index,
    required IconData icon,
    required String label,
    required int count,
  }) {
    final selected = _savedTab == index;
    return InkWell(
      borderRadius: BorderRadius.circular(12),
      onTap: () => setState(() => _savedTab = index),
      child: Container(
        padding: const EdgeInsets.symmetric(vertical: 9, horizontal: 8),
        decoration: BoxDecoration(
          borderRadius: BorderRadius.circular(12),
          color: selected
              ? VolnaColors.aqua.withValues(alpha: 0.16)
              : Colors.transparent,
          border: Border.all(
            color: selected
                ? VolnaColors.aqua.withValues(alpha: 0.38)
                : VolnaColors.strokeSoft,
          ),
        ),
        child: Row(
          mainAxisAlignment: MainAxisAlignment.center,
          children: [
            Icon(
              icon,
              size: 17,
              color: selected ? VolnaColors.aqua : VolnaColors.textFaint,
            ),
            const SizedBox(width: 7),
            Flexible(
              child: Text(
                count > 0 ? '$label · $count' : label,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w700,
                  color: selected ? VolnaColors.text : VolnaColors.textMuted,
                ),
              ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _savedTile(_SavedRoom room) {
    final isOwner = room.role == 'owner';
    final personal = ProfileStore.personal[room.roomId];
    final isActive = _snapshot != null &&
        _snapshot!.phase != 'idle' &&
        _snapshot!.roomId == room.roomId;
    final snap = isActive ? _snapshot : null;
    final color = personal != null
        ? VolnaColors.aqua
        : (isOwner ? VolnaColors.amber : VolnaColors.violet);
    final title = personal != null && personal.title.trim().isNotEmpty
        ? personal.title.trim()
        : (room.nickname.isEmpty ? 'Чат' : room.nickname);
    String preview;
    if (snap != null && snap.messages.isNotEmpty) {
      final last = snap.messages.last;
      final prefix = last.mine
          ? 'Вы: '
          : (personal != null
              ? ''
              : '${last.nickname.isEmpty ? 'Участник' : last.nickname}: ');
      preview = '$prefix${_messagePreview(last)}';
    } else if (personal != null) {
      preview = snap?.typing.isNotEmpty == true ? 'печатает…' : 'Личный чат';
    } else {
      preview = 'Группа · ${room.messages} сообщ.';
    }
    final time = _formatListTime(room.updatedAtMs);
    return Material(
      color: Colors.transparent,
      child: InkWell(
        borderRadius: BorderRadius.circular(12),
        onTap: () => _openSavedRoom(room),
        child: Padding(
          padding: const EdgeInsets.fromLTRB(4, 9, 2, 9),
          child: Row(
            children: [
              if (personal != null)
                _AvatarView(
                  avatar: personal.avatar,
                  initial: title.isEmpty
                      ? '?'
                      : title.substring(0, 1).toUpperCase(),
                  color: color,
                  size: 48,
                )
              else
                Container(
                  width: 48,
                  height: 48,
                  decoration: BoxDecoration(
                    shape: BoxShape.circle,
                    gradient: LinearGradient(
                      begin: Alignment.topLeft,
                      end: Alignment.bottomRight,
                      colors: [
                        VolnaColors.violet.withValues(alpha: 0.75),
                        VolnaColors.aqua.withValues(alpha: 0.55),
                      ],
                    ),
                  ),
                  alignment: Alignment.center,
                  child: const Icon(
                    Icons.groups_rounded,
                    size: 24,
                    color: Colors.white,
                  ),
                ),
              const SizedBox(width: 12),
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Row(
                      children: [
                        Expanded(
                          child: Text(
                            title,
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: const TextStyle(
                              fontSize: 14.5,
                              fontWeight: FontWeight.w700,
                              color: VolnaColors.text,
                            ),
                          ),
                        ),
                        if (time.isNotEmpty) ...[
                          const SizedBox(width: 6),
                          Text(
                            time,
                            style: TextStyle(
                              fontSize: 11,
                              fontWeight: FontWeight.w600,
                              color: isActive
                                  ? VolnaColors.aqua
                                  : VolnaColors.textFaint,
                            ),
                          ),
                        ],
                      ],
                    ),
                    const SizedBox(height: 3),
                    Row(
                      children: [
                        Expanded(
                          child: Text(
                            preview,
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: TextStyle(
                              fontSize: 12.5,
                              color: snap?.typing.isNotEmpty == true &&
                                      personal != null
                                  ? VolnaColors.aqua
                                  : VolnaColors.textMuted,
                            ),
                          ),
                        ),
                        if (isActive) ...[
                          const SizedBox(width: 6),
                          Container(
                            width: 8,
                            height: 8,
                            decoration: const BoxDecoration(
                              shape: BoxShape.circle,
                              color: VolnaColors.aqua,
                            ),
                          ),
                        ],
                      ],
                    ),
                  ],
                ),
              ),
              if ((_unread[room.roomId] ?? 0) > 0)
                Container(
                  margin: const EdgeInsets.only(left: 4),
                  padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 2),
                  decoration: BoxDecoration(
                    color: VolnaColors.aqua,
                    borderRadius: BorderRadius.circular(12),
                  ),
                  child: Text(
                    '${_unread[room.roomId]}',
                    style: const TextStyle(
                      color: Color(0xFF04141A),
                      fontSize: 11,
                      fontWeight: FontWeight.w800,
                    ),
                  ),
                ),
              IconButton(
                tooltip: 'Удалить',
                visualDensity: VisualDensity.compact,
                onPressed: () => _deleteSavedRoom(room),
                icon: const Icon(
                  Icons.delete_outline_rounded,
                  size: 17,
                  color: VolnaColors.textFaint,
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _howItWorks() {
    const bullets = [
      (
        'Комната живёт внутри обычного VK-звонка. Владелец создаёт её с паролем, остальные заходят по ссылке и паролю.',
        VolnaColors.aqua,
      ),
      (
        'Можно выбрать режим без входа в VK (гостевой доступ VK Teams) или войти в свой аккаунт VK.',
        VolnaColors.amber,
      ),
      (
        'Владелец вручную впускает каждого нового участника — в комнате до 20 человек, включая владельца.',
        VolnaColors.violet,
      ),
      (
        'Сообщения шифруются на устройствах участников (AES-256-GCM), ключ комнаты передаётся новым участникам по X25519.',
        VolnaColors.aqua,
      ),
      (
        'История хранится только локально в зашифрованном виде; новые участники получают её от владельца.',
        VolnaColors.violet,
      ),
      (
        '«Выйти» оставляет комнату сохранённой на устройстве в зашифрованном виде — вернуться в неё можно по паролю.',
        VolnaColors.amber,
      ),
    ];
    return VolnaCard(
      padding: const EdgeInsets.fromLTRB(18, 16, 18, 10),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          const Row(
            children: [
              Icon(Icons.waves_rounded, size: 18, color: VolnaColors.aqua),
              SizedBox(width: 8),
              Text(
                'Как устроена «Волна»',
                style: TextStyle(
                  fontSize: 14,
                  fontWeight: FontWeight.w800,
                  color: VolnaColors.text,
                ),
              ),
            ],
          ),
          const SizedBox(height: 12),
          LayoutBuilder(
            builder: (context, constraints) {
              if (constraints.maxWidth >= 620) {
                return Row(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Expanded(
                      child: Column(
                        children: [
                          for (final item in bullets.sublist(0, 3))
                            VolnaBullet(item.$1, accent: item.$2),
                        ],
                      ),
                    ),
                    const SizedBox(width: 18),
                    Expanded(
                      child: Column(
                        children: [
                          for (final item in bullets.sublist(3))
                            VolnaBullet(item.$1, accent: item.$2),
                        ],
                      ),
                    ),
                  ],
                );
              }
              return Column(
                children: [
                  for (final item in bullets)
                    VolnaBullet(item.$1, accent: item.$2),
                ],
              );
            },
          ),
        ],
      ),
    );
  }

  // -------------------------------------------------------------------------
  // Активная комната
  // -------------------------------------------------------------------------

  Widget _buildSession(_Snapshot snap, bool compact) {
    final personal = _isPersonalRoom(snap.roomId);
    final canApproveBar = !personal && snap.canApprove;
    final connected = snap.phase == 'connected';
    final failed = snap.phase == 'failed';
    final link = snap.link;
    // На телефоне с открытой клавиатурой прячем строку ссылки, чтобы
    // освободить место для переписки и поля ввода.
    final typingCompact =
        compact && MediaQuery.viewInsetsOf(context).bottom > 0;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        if (personal)
          _personalChatTopBar(
            snap,
            connected: connected,
            failed: failed,
            compact: compact,
          )
        else
          _roomTopBar(
            snap,
            connected: connected,
            failed: failed,
            compact: compact,
          ),
        if (snap.pinnedIds.isNotEmpty && !typingCompact) ...[
          const SizedBox(height: 8),
          _pinnedBar(snap),
        ],
        if (!personal && link != null && link.isNotEmpty && !typingCompact) ...[
          const SizedBox(height: 10),
          _linkBar(link),
        ],
        if (!personal && canApproveBar && connected && !typingCompact) ...[
          const SizedBox(height: 10),
          _autoApproveBar(snap),
        ],
        if (snap.error != null) ...[
          const SizedBox(height: 10),
          _banner(
            icon: Icons.error_outline_rounded,
            color: VolnaColors.coral,
            text: snap.error!,
          ),
        ] else if (snap.status != null && (!personal || !connected)) ...[
          const SizedBox(height: 10),
          _banner(
            icon: Icons.info_outline_rounded,
            color: VolnaColors.aqua,
            text: snap.status!,
            spinner: !connected,
          ),
        ],
        SizedBox(height: compact ? 8 : 12),
        Expanded(
          child: failed
              ? _buildFailed(snap)
              : personal
                  ? _buildChatArea(snap, compact: compact)
                  : compact
                      ? _buildCompactSessionBody(snap)
                      : Row(
                          crossAxisAlignment: CrossAxisAlignment.stretch,
                          children: [
                            SizedBox(
                              width: 300,
                              child: Column(
                                crossAxisAlignment: CrossAxisAlignment.stretch,
                                children: [
                                  if (canApproveBar) ...[
                                    Expanded(flex: 4, child: _pendingCard(snap)),
                                    const SizedBox(height: 12),
                                  ],
                                  Expanded(
                                    flex: canApproveBar ? 5 : 1,
                                    child: _membersCard(snap),
                                  ),
                                ],
                              ),
                            ),
                            const SizedBox(width: 16),
                            Expanded(child: _buildChatArea(snap)),
                          ],
                        ),
        ),
      ],
    );
  }

  Widget _personalChatTopBar(
    _Snapshot snap, {
    required bool connected,
    required bool failed,
    required bool compact,
  }) {
    final other = _otherMember(snap);
    final title = _personalTitle(snap, other);
    final metaAvatar =
        snap.roomId == null ? '' : (ProfileStore.personal[snap.roomId]?.avatar ?? '');
    final avatar = (other?.avatar ?? '').isNotEmpty ? other!.avatar! : metaAvatar;
    final String subtitle;
    final bool online;
    if (failed) {
      subtitle = 'ошибка подключения';
      online = false;
    } else if (!connected) {
      subtitle = 'подключение…';
      online = false;
    } else if (snap.typing.isNotEmpty) {
      subtitle = 'печатает…';
      online = true;
    } else {
      online = other?.online ?? false;
      subtitle = online ? 'в сети' : 'не в сети';
    }
    return VolnaCard(
      padding: const EdgeInsets.fromLTRB(4, 6, 2, 6),
      child: Row(
        children: [
          IconButton(
            tooltip: 'К списку чатов (остаться в звонке)',
            onPressed: () => setState(() => _minimized = true),
            icon: const Icon(
              Icons.arrow_back_rounded,
              size: 22,
              color: VolnaColors.aqua,
            ),
          ),
          Expanded(
            child: InkWell(
              borderRadius: BorderRadius.circular(14),
              onTap: () => _showFriendProfile(snap, other, title),
              child: Padding(
                padding: const EdgeInsets.symmetric(vertical: 2, horizontal: 2),
                child: Row(
                  children: [
                    _AvatarView(
                      avatar: avatar,
                      initial: title.isEmpty
                          ? '?'
                          : title.substring(0, 1).toUpperCase(),
                      color: VolnaColors.aqua,
                      size: compact ? 36 : 40,
                    ),
                    const SizedBox(width: 10),
                    Expanded(
                      child: Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        mainAxisSize: MainAxisSize.min,
                        children: [
                          Text(
                            title,
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: TextStyle(
                              fontSize: compact ? 15.5 : 16.5,
                              fontWeight: FontWeight.w800,
                              color: VolnaColors.text,
                            ),
                          ),
                          const SizedBox(height: 2),
                          Row(
                            children: [
                              Container(
                                width: 7,
                                height: 7,
                                decoration: BoxDecoration(
                                  shape: BoxShape.circle,
                                  color: online
                                      ? VolnaColors.aqua
                                      : VolnaColors.textFaint
                                          .withValues(alpha: 0.6),
                                ),
                              ),
                              const SizedBox(width: 5),
                              Flexible(
                                child: Text(
                                  subtitle,
                                  maxLines: 1,
                                  overflow: TextOverflow.ellipsis,
                                  style: TextStyle(
                                    fontSize: 11.5,
                                    fontWeight: FontWeight.w600,
                                    color: snap.typing.isNotEmpty
                                        ? VolnaColors.aqua
                                        : VolnaColors.textMuted,
                                  ),
                                ),
                              ),
                            ],
                          ),
                        ],
                      ),
                    ),
                  ],
                ),
              ),
            ),
          ),
          IconButton(
            tooltip: 'Поиск по чату',
            onPressed: connected ? () => _showChatSearch(snap) : null,
            icon: Icon(
              Icons.search_rounded,
              size: 21,
              color: connected ? VolnaColors.textMuted : VolnaColors.textFaint,
            ),
          ),
          IconButton(
            tooltip: 'Позвонить',
            onPressed: connected &&
                    !failed &&
                    other != null &&
                    !_callController.inCall
                ? () => _startVoiceCall(other)
                : null,
            icon: Icon(
              Icons.call_rounded,
              size: 22,
              color: connected && other != null
                  ? VolnaColors.aqua
                  : VolnaColors.textFaint,
            ),
          ),
          IconButton(
            tooltip: 'Видеозвонок',
            onPressed: connected &&
                    !failed &&
                    other != null &&
                    !_callController.inCall
                ? () => _startVoiceCall(other, video: true)
                : null,
            icon: Icon(
              Icons.videocam_rounded,
              size: 23,
              color: connected && other != null
                  ? VolnaColors.aqua
                  : VolnaColors.textFaint,
            ),
          ),
          PopupMenuButton<String>(
            tooltip: 'Действия',
            padding: EdgeInsets.zero,
            icon: const Icon(
              Icons.more_vert_rounded,
              size: 20,
              color: VolnaColors.textMuted,
            ),
            onSelected: (value) {
              if (value == 'gallery' && connected) {
                unawaited(_showChatGallery(snap));
              } else if (value == 'invite' && snap.link != null) {
                _showInviteDialog(snap.link!, personal: true);
              } else if (value == 'exit') {
                _disconnect();
              }
            },
            itemBuilder: (_) => [
              if (connected)
                const PopupMenuItem(
                  value: 'gallery',
                  child: Row(
                    children: [
                      Icon(
                        Icons.photo_library_rounded,
                        size: 18,
                        color: VolnaColors.aqua,
                      ),
                      SizedBox(width: 8),
                      Text('Галерея чата'),
                    ],
                  ),
                ),
              if (snap.link != null && snap.link!.isNotEmpty)
                const PopupMenuItem(
                  value: 'invite',
                  child: Row(
                    children: [
                      Icon(
                        Icons.qr_code_2_rounded,
                        size: 18,
                        color: VolnaColors.aqua,
                      ),
                      SizedBox(width: 8),
                      Text('Приглашение (QR)'),
                    ],
                  ),
                ),
              const PopupMenuItem(
                value: 'exit',
                child: Row(
                  children: [
                    Icon(
                      Icons.logout_rounded,
                      size: 18,
                      color: VolnaColors.coral,
                    ),
                    SizedBox(width: 8),
                    Text(
                      'Выйти из чата',
                      style: TextStyle(color: VolnaColors.coral),
                    ),
                  ],
                ),
              ),
            ],
          ),
        ],
      ),
    );
  }

  Future<void> _showFriendProfile(
    _Snapshot snap,
    _Member? other,
    String title,
  ) async {
    final online = other?.online ?? false;
    final avatar = (other?.avatar ?? '').isNotEmpty
        ? other!.avatar!
        : (snap.roomId == null
            ? ''
            : ProfileStore.personal[snap.roomId]?.avatar ?? '');
    await showDialog<void>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Профиль'),
        content: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            _AvatarView(
              avatar: avatar,
              initial: title.isEmpty ? '?' : title.substring(0, 1).toUpperCase(),
              color: VolnaColors.aqua,
              size: 88,
            ),
            const SizedBox(height: 12),
            Text(
              title,
              textAlign: TextAlign.center,
              style: const TextStyle(
                fontSize: 18,
                fontWeight: FontWeight.w800,
                color: VolnaColors.text,
              ),
            ),
            const SizedBox(height: 4),
            Text(
              snap.phase != 'connected'
                  ? 'подключение…'
                  : online
                      ? 'в сети'
                      : 'не в сети',
              style: TextStyle(
                fontSize: 13,
                fontWeight: FontWeight.w600,
                color: online ? VolnaColors.aqua : VolnaColors.textMuted,
              ),
            ),
            if ((other?.bio ?? '').trim().isNotEmpty) ...[
              const SizedBox(height: 10),
              Container(
                width: double.infinity,
                padding: const EdgeInsets.all(10),
                decoration: BoxDecoration(
                  color: VolnaColors.surfaceHigh.withValues(alpha: 0.55),
                  borderRadius: BorderRadius.circular(12),
                  border: Border.all(color: VolnaColors.strokeSoft),
                ),
                child: Text(
                  other!.bio!.trim(),
                  textAlign: TextAlign.center,
                  style: const TextStyle(
                    fontSize: 12.5,
                    color: VolnaColors.text,
                    height: 1.4,
                  ),
                ),
              ),
            ],
            const SizedBox(height: 10),
            Text(
              'Личный чат · один постоянный звонок',
              textAlign: TextAlign.center,
              style: const TextStyle(
                fontSize: 12,
                color: VolnaColors.textFaint,
              ),
            ),
          ],
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx),
            child: const Text('Закрыть'),
          ),
        ],
      ),
    );
  }

  /// Мобильная раскладка активной комнаты: вкладки «Чат» и «Участники»
  /// вместо боковой колонки.
  Widget _buildCompactSessionBody(_Snapshot snap) {
    final pendingHeight =
        (64.0 + snap.pending.length * 58.0).clamp(130.0, 280.0).toDouble();
    final membersHeight =
        (86.0 + snap.members.length * 38.0).clamp(130.0, 380.0).toDouble();
    final showMembers = _compactTab == 1;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        _compactTabs(snap),
        const SizedBox(height: 10),
        Expanded(
          child: showMembers
              ? SingleChildScrollView(
                  padding: const EdgeInsets.only(bottom: 4),
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.stretch,
                    children: [
                      if (snap.canApprove) ...[
                        SizedBox(
                          height: pendingHeight,
                          child: _pendingCard(snap),
                        ),
                        const SizedBox(height: 10),
                      ],
                      SizedBox(
                        height: membersHeight,
                        child: _membersCard(snap),
                      ),
                    ],
                  ),
                )
              : _buildChatArea(snap, compact: true),
        ),
      ],
    );
  }

  Widget _compactTabs(_Snapshot snap) {
    final pending = snap.pending.length;
    return Container(
      padding: const EdgeInsets.all(4),
      decoration: BoxDecoration(
        color: VolnaColors.bgDeep.withValues(alpha: 0.55),
        borderRadius: BorderRadius.circular(15),
        border: Border.all(color: VolnaColors.strokeSoft),
      ),
      child: Row(
        children: [
          Expanded(
            child: _compactTabButton(
              index: 0,
              icon: Icons.forum_rounded,
              label: 'Чат',
            ),
          ),
          Expanded(
            child: _compactTabButton(
              index: 1,
              icon: Icons.groups_rounded,
              label: 'Участники',
              badge: pending > 0 ? '$pending' : null,
            ),
          ),
        ],
      ),
    );
  }

  Widget _compactTabButton({
    required int index,
    required IconData icon,
    required String label,
    String? badge,
  }) {
    final selected = _compactTab == index;
    final radius = BorderRadius.circular(11);
    return Material(
      color: Colors.transparent,
      borderRadius: radius,
      child: InkWell(
        borderRadius: radius,
        onTap: () => setState(() => _compactTab = index),
        child: AnimatedContainer(
          duration: const Duration(milliseconds: 170),
          padding: const EdgeInsets.symmetric(vertical: 10, horizontal: 6),
          decoration: BoxDecoration(
            borderRadius: radius,
            gradient: selected
                ? LinearGradient(
                    colors: [
                      VolnaColors.aqua.withValues(alpha: 0.2),
                      VolnaColors.aqua.withValues(alpha: 0.08),
                    ],
                  )
                : null,
            border: Border.all(
              color: selected
                  ? VolnaColors.aqua.withValues(alpha: 0.45)
                  : Colors.transparent,
            ),
          ),
          child: Row(
            mainAxisAlignment: MainAxisAlignment.center,
            children: [
              Icon(
                icon,
                size: 17,
                color: selected ? VolnaColors.aqua : VolnaColors.textFaint,
              ),
              const SizedBox(width: 7),
              Flexible(
                child: Text(
                  label,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: TextStyle(
                    fontSize: 13.5,
                    fontWeight: FontWeight.w700,
                    color: selected ? VolnaColors.text : VolnaColors.textMuted,
                  ),
                ),
              ),
              if (badge != null) ...[
                const SizedBox(width: 6),
                Container(
                  padding: const EdgeInsets.symmetric(
                    horizontal: 6,
                    vertical: 1,
                  ),
                  decoration: BoxDecoration(
                    color: VolnaColors.amber.withValues(alpha: 0.18),
                    borderRadius: BorderRadius.circular(20),
                  ),
                  child: Text(
                    badge,
                    style: const TextStyle(
                      fontSize: 11,
                      fontWeight: FontWeight.w800,
                      color: VolnaColors.amber,
                    ),
                  ),
                ),
              ],
            ],
          ),
        ),
      ),
    );
  }

  Widget _roomTopBar(
    _Snapshot snap, {
    required bool connected,
    required bool failed,
    required bool compact,
  }) {
    final isOwner = snap.isOwner;
    final disconnectLabel = connected || failed ? 'Выйти' : 'Отменить';
    final subtitle = isOwner
        ? 'Вы — владелец и подтверждаете новых участников'
        : snap.ownerless
            ? 'Комната без владельца — вы обычный участник'
            : 'Вы — участник комнаты';
    final button = OutlinedButton.icon(
      onPressed: _busy ? null : _disconnect,
      icon: Icon(Icons.logout_rounded, size: compact ? 16 : 17),
      label: Text(disconnectLabel),
      style: OutlinedButton.styleFrom(
        foregroundColor: VolnaColors.coral,
        side: BorderSide(
          color: VolnaColors.coral.withValues(alpha: 0.5),
        ),
        backgroundColor: VolnaColors.coral.withValues(alpha: 0.07),
        padding: compact
            ? const EdgeInsets.symmetric(horizontal: 10, vertical: 9)
            : const EdgeInsets.symmetric(horizontal: 14, vertical: 12),
        minimumSize: compact ? Size.zero : null,
        tapTargetSize: compact
            ? MaterialTapTargetSize.shrinkWrap
            : MaterialTapTargetSize.padded,
        textStyle: compact
            ? const TextStyle(fontSize: 12, fontWeight: FontWeight.w700)
            : null,
        shape: RoundedRectangleBorder(
          borderRadius: BorderRadius.circular(compact ? 10 : 12),
        ),
      ),
    );
    final minimizeButton = IconButton(
      tooltip: 'Свернуть чат (остаться в звонке)',
      visualDensity: VisualDensity.compact,
      onPressed: failed ? null : () => setState(() => _minimized = true),
      icon: const Icon(
        Icons.minimize_rounded,
        size: 20,
        color: VolnaColors.aqua,
      ),
    );
    final searchButton = IconButton(
      tooltip: 'Поиск по чату',
      visualDensity: VisualDensity.compact,
      onPressed: connected ? () => _showChatSearch(snap) : null,
      icon: Icon(
        Icons.search_rounded,
        size: 20,
        color: connected ? VolnaColors.textMuted : VolnaColors.textFaint,
      ),
    );
    final galleryButton = IconButton(
      tooltip: 'Галерея чата',
      visualDensity: VisualDensity.compact,
      onPressed: connected ? () => _showChatGallery(snap) : null,
      icon: Icon(
        Icons.photo_library_rounded,
        size: 20,
        color: connected ? VolnaColors.textMuted : VolnaColors.textFaint,
      ),
    );
    final groupCallButton = IconButton(
      tooltip: 'Групповой звонок',
      visualDensity: VisualDensity.compact,
      onPressed: connected &&
              !failed &&
              !_groupCall.inCall &&
              !_callController.inCall
          ? _startGroupCall
          : null,
      icon: Icon(
        Icons.phone_in_talk_rounded,
        size: 20,
        color: connected ? VolnaColors.aqua : VolnaColors.textFaint,
      ),
    );

    if (compact) {
      return VolnaCard(
        padding: const EdgeInsets.fromLTRB(12, 10, 12, 11),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            Row(
              children: [
                const VolnaMark(size: 32),
                const SizedBox(width: 10),
                const Expanded(
                  child: Text(
                    'Комната',
                    style: TextStyle(
                      fontSize: 20,
                      fontWeight: FontWeight.w800,
                      color: VolnaColors.text,
                      height: 1.15,
                    ),
                  ),
                ),
                const SizedBox(width: 2),
                galleryButton,
                const SizedBox(width: 2),
                groupCallButton,
                const SizedBox(width: 2),
                searchButton,
                const SizedBox(width: 2),
                minimizeButton,
                const SizedBox(width: 2),
                button,
              ],
            ),
            const SizedBox(height: 8),
            Wrap(
              spacing: 6,
              runSpacing: 6,
              crossAxisAlignment: WrapCrossAlignment.center,
              children: [_phaseChip(snap.phase), _e2eeChip()],
            ),
            const SizedBox(height: 6),
            Text(
              subtitle,
              maxLines: 2,
              overflow: TextOverflow.ellipsis,
              style: const TextStyle(
                color: VolnaColors.textMuted,
                fontSize: 12,
              ),
            ),
          ],
        ),
      );
    }

    return VolnaCard(
      padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 12),
      child: Row(
        children: [
          const VolnaMark(size: 34),
          const SizedBox(width: 12),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Row(
                  children: [
                    const Text(
                      'Комната',
                      style: TextStyle(
                        fontSize: 21,
                        fontWeight: FontWeight.w800,
                        color: VolnaColors.text,
                        height: 1.15,
                      ),
                    ),
                    const SizedBox(width: 10),
                    _phaseChip(snap.phase),
                    const SizedBox(width: 7),
                    _e2eeChip(),
                  ],
                ),
                const SizedBox(height: 4),
                Text(
                  subtitle,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    color: VolnaColors.textMuted,
                    fontSize: 12.5,
                  ),
                ),
              ],
            ),
          ),
          const SizedBox(width: 2),
          galleryButton,
          const SizedBox(width: 2),
          groupCallButton,
          const SizedBox(width: 2),
          searchButton,
          const SizedBox(width: 2),
          minimizeButton,
          const SizedBox(width: 4),
          button,
        ],
      ),
    );
  }

  Widget _buildFailed(_Snapshot snap) {
    return SingleChildScrollView(
      padding: const EdgeInsets.symmetric(vertical: 8),
      child: Center(
        child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 540),
        child: VolnaCard(
          padding: const EdgeInsets.all(26),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              Container(
                width: 60,
                height: 60,
                decoration: BoxDecoration(
                  shape: BoxShape.circle,
                  color: VolnaColors.coral.withValues(alpha: 0.12),
                  border: Border.all(
                    color: VolnaColors.coral.withValues(alpha: 0.35),
                  ),
                ),
                child: const Icon(
                  Icons.cloud_off_rounded,
                  size: 29,
                  color: VolnaColors.coral,
                ),
              ),
              const SizedBox(height: 14),
              const Text(
                'Комната не работает',
                style: TextStyle(
                  fontSize: 19,
                  fontWeight: FontWeight.w800,
                  color: VolnaColors.text,
                ),
              ),
              const SizedBox(height: 8),
              Text(
                snap.error ?? 'Произошла неизвестная ошибка',
                textAlign: TextAlign.center,
                style: const TextStyle(
                  color: VolnaColors.textMuted,
                  fontSize: 13,
                  height: 1.45,
                ),
              ),
              const SizedBox(height: 10),
              const Text(
                'Нажмите «Выйти», чтобы вернуться в лобби. Комната сохранится '
                'на устройстве в зашифрованном виде — вернуться в неё можно '
                'будет по паролю.',
                textAlign: TextAlign.center,
                style: TextStyle(
                  color: VolnaColors.textFaint,
                  fontSize: 12,
                  height: 1.4,
                ),
              ),
              const SizedBox(height: 18),
              SizedBox(
                width: 220,
                child: VolnaPrimaryButton(
                  label: 'Выйти',
                  icon: Icons.logout_rounded,
                  onPressed: _busy ? null : _disconnect,
                ),
              ),
            ],
          ),
        ),
        ),
      ),
    );
  }

  Widget _linkBar(String link) {
    final code = roomCodeFromLink(link);
    return Container(
      padding: const EdgeInsets.fromLTRB(14, 7, 8, 7),
      decoration: BoxDecoration(
        color: VolnaColors.surfaceHigh.withValues(alpha: 0.55),
        borderRadius: BorderRadius.circular(14),
        border: Border.all(color: VolnaColors.strokeSoft),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Row(
            children: [
              const Icon(Icons.tag_rounded, size: 18, color: VolnaColors.aqua),
              const SizedBox(width: 9),
              Expanded(
                child: SelectableText(
                  'Код комнаты: $code',
                  maxLines: 1,
                  style: const TextStyle(
                    color: VolnaColors.text,
                    fontSize: 12.5,
                    fontWeight: FontWeight.w700,
                  ),
                ),
              ),
              IconButton(
                tooltip: 'Приглашение и QR-код',
                visualDensity: VisualDensity.compact,
                onPressed: () => _showInviteDialog(link),
                icon: const Icon(
                  Icons.qr_code_2_rounded,
                  size: 19,
                  color: VolnaColors.aqua,
                ),
              ),
              IconButton(
                tooltip: 'Скопировать код',
                visualDensity: VisualDensity.compact,
                onPressed: () => _copyValue(code, 'Код комнаты скопирован'),
                icon: const Icon(
                  Icons.copy_rounded,
                  size: 17,
                  color: VolnaColors.aqua,
                ),
              ),
            ],
          ),
          Row(
            children: [
              const Icon(Icons.link_rounded, size: 16, color: VolnaColors.textMuted),
              const SizedBox(width: 9),
              Expanded(
                child: SelectableText(
                  link,
                  maxLines: 1,
                  style: const TextStyle(
                    color: VolnaColors.textMuted,
                    fontSize: 11.5,
                  ),
                ),
              ),
              IconButton(
                tooltip: 'Скопировать ссылку',
                visualDensity: VisualDensity.compact,
                onPressed: () => _copyValue(link, 'Ссылка скопирована'),
                icon: const Icon(
                  Icons.link_rounded,
                  size: 17,
                  color: VolnaColors.aqua,
                ),
              ),
            ],
          ),
        ],
      ),
    );
  }

  Widget _autoApproveBar(_Snapshot snap) {
    final color = _autoApprove ? VolnaColors.aqua : VolnaColors.amber;
    return Container(
      padding: const EdgeInsets.fromLTRB(14, 7, 8, 7),
      decoration: BoxDecoration(
        color: VolnaColors.surfaceHigh.withValues(alpha: 0.55),
        borderRadius: BorderRadius.circular(14),
        border: Border.all(color: VolnaColors.strokeSoft),
      ),
      child: Row(
        children: [
          Icon(
            _autoApprove
                ? Icons.how_to_reg_rounded
                : Icons.pending_actions_rounded,
            size: 18,
            color: color,
          ),
          const SizedBox(width: 9),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  _autoApprove
                      ? 'Впускать автоматически'
                      : 'Впускать по заявкам',
                  style: const TextStyle(
                    color: VolnaColors.text,
                    fontSize: 12.5,
                    fontWeight: FontWeight.w700,
                  ),
                ),
                const SizedBox(height: 1),
                Text(
                  _autoApprove
                      ? 'Новые участники подключаются без подтверждения'
                      : 'Новые участники ждут вашего подтверждения',
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    color: VolnaColors.textMuted,
                    fontSize: 11,
                  ),
                ),
              ],
            ),
          ),
          Switch.adaptive(
            value: _autoApprove,
            activeThumbColor: VolnaColors.aquaBright,
            activeTrackColor: VolnaColors.aquaDeep,
            onChanged: (value) {
              setState(() {
                _autoApprove = value;
                if (value) _autoApproving.clear();
              });
              if (value) {
                final snap = _snapshot;
                if (snap != null) _maybeAutoApprove(snap);
              }
            },
          ),
          if (snap.isOwner)
            IconButton(
              tooltip: 'Удалить комнату',
              visualDensity: VisualDensity.compact,
              onPressed: _confirmDeleteRoom,
              icon: const Icon(
                Icons.delete_forever_rounded,
                size: 20,
                color: VolnaColors.coral,
              ),
            ),
        ],
      ),
    );
  }

  Widget _banner({
    required IconData icon,
    required Color color,
    required String text,
    bool spinner = false,
  }) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 13, vertical: 10),
      decoration: BoxDecoration(
        color: color.withValues(alpha: 0.09),
        borderRadius: BorderRadius.circular(13),
        border: Border.all(color: color.withValues(alpha: 0.3)),
      ),
      child: Row(
        children: [
          if (spinner)
            SizedBox(
              width: 16,
              height: 16,
              child: CircularProgressIndicator(strokeWidth: 2, color: color),
            )
          else
            Icon(icon, size: 18, color: color),
          const SizedBox(width: 10),
          Expanded(
            child: Text(
              text,
              style: TextStyle(color: color, fontSize: 13, height: 1.35),
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildChatArea(_Snapshot snap, {bool compact = false}) {
    final connected = snap.phase == 'connected';
    final canModerate = snap.isOwner ||
        snap.members.any((member) => member.id == snap.memberId && member.isAdmin);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Expanded(
          child: Container(
            decoration: BoxDecoration(
              gradient: LinearGradient(
                begin: Alignment.topCenter,
                end: Alignment.bottomCenter,
                colors: volnaLiquidGlass
                    ? [
                        Colors.white.withValues(alpha: 0.10),
                        VolnaColors.surface.withValues(alpha: 0.22),
                      ]
                    : [
                        VolnaColors.surface.withValues(alpha: 0.82),
                        VolnaColors.surface.withValues(alpha: 0.62),
                      ],
              ),
              borderRadius: BorderRadius.circular(volnaLiquidGlass ? 26 : 20),
              border: Border.all(
                color: volnaLiquidGlass
                    ? Colors.white.withValues(alpha: 0.18)
                    : VolnaColors.strokeSoft,
              ),
            ),
            clipBehavior: Clip.antiAlias,
            child: snap.messages.isEmpty
                ? _emptyMessages(snap.phase)
                : ListView.builder(
                    controller: _scroll,
                    reverse: true,
                    padding: compact
                        ? const EdgeInsets.fromLTRB(10, 8, 10, 12)
                        : const EdgeInsets.fromLTRB(16, 8, 16, 14),
                    itemCount: snap.messages.length,
                    itemBuilder: (_, index) {
                      final message =
                          snap.messages[snap.messages.length - 1 - index];
                      String? senderAvatar;
                      for (final member in snap.members) {
                        if (member.id == message.senderId) {
                          senderAvatar = member.avatar;
                          break;
                        }
                      }
                      return _AnimatedMessage(
                        key: ValueKey('msg-${message.id}'),
                        child: _SwipeToReply(
                          enabled: connected && message.id.isNotEmpty,
                          onReply: () => _startReply(message),
                          child: GestureDetector(
                            behavior: HitTestBehavior.opaque,
                            onLongPress: () =>
                                _showMessageMenu(message, snap, canModerate),
                            child: _MessageBubble(
                              message: message,
                              avatar: senderAvatar,
                              highlight: message.id == _highlightMessageId,
                              onCancelAttachment: _cancelAttachment,
                            ),
                          ),
                        ),
                      );
                    },
                  ),
          ),
        ),
        AnimatedSwitcher(
          duration: const Duration(milliseconds: 180),
          switchInCurve: Curves.easeOutCubic,
          switchOutCurve: Curves.easeInCubic,
          child: snap.typing.isEmpty
              ? const SizedBox.shrink(key: ValueKey('typing-off'))
              : Padding(
                  key: const ValueKey('typing-on'),
                  padding: const EdgeInsets.fromLTRB(14, 6, 14, 0),
                  child: Row(
                    children: [
                      const SizedBox(
                        width: 12,
                        height: 12,
                        child: CircularProgressIndicator(strokeWidth: 1.8),
                      ),
                      const SizedBox(width: 8),
                      Expanded(
                        child: Text(
                          snap.typing.length == 1
                              ? '${snap.typing.first} печатает…'
                              : '${snap.typing.join(', ')} печатают…',
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: const TextStyle(
                            color: VolnaColors.aqua,
                            fontSize: 12,
                            fontWeight: FontWeight.w600,
                          ),
                        ),
                      ),
                    ],
                  ),
                ),
        ),
        AnimatedSwitcher(
          duration: const Duration(milliseconds: 180),
          switchInCurve: Curves.easeOutCubic,
          switchOutCurve: Curves.easeInCubic,
          transitionBuilder: (child, animation) => SizeTransition(
            sizeFactor: animation,
            alignment: Alignment.topCenter,
            child: FadeTransition(opacity: animation, child: child),
          ),
          child: _replyingTo == null
              ? const SizedBox.shrink(key: ValueKey('reply-off'))
              : Padding(
                  key: ValueKey('reply-${_replyingTo!.id}'),
                  padding: const EdgeInsets.fromLTRB(6, 8, 6, 0),
                  child: _replyComposer(_replyingTo!),
                ),
        ),
        SizedBox(height: compact ? 8 : 12),
        Container(
          padding: const EdgeInsets.all(5),
          decoration: BoxDecoration(
            color: volnaLiquidGlass
                ? Colors.white.withValues(alpha: 0.10)
                : VolnaColors.surfaceHigh.withValues(alpha: 0.82),
            gradient: volnaLiquidGlass
                ? LinearGradient(
                    begin: Alignment.topLeft,
                    end: Alignment.bottomRight,
                    colors: [
                      Colors.white.withValues(alpha: 0.20),
                      VolnaColors.aqua.withValues(alpha: 0.08),
                      Colors.white.withValues(alpha: 0.06),
                    ],
                  )
                : null,
            borderRadius: BorderRadius.circular(volnaLiquidGlass ? 28 : 26),
            border: Border.all(
              color: volnaLiquidGlass
                  ? Colors.white.withValues(alpha: 0.26)
                  : VolnaColors.strokeSoft,
            ),
            boxShadow: volnaLiquidGlass
                ? [
                    BoxShadow(
                      color: Colors.black.withValues(alpha: 0.20),
                      blurRadius: 22,
                      spreadRadius: -4,
                      offset: const Offset(0, 10),
                    ),
                  ]
                : null,
          ),
          child: _recording
              ? _recordingBar()
              : Row(
            crossAxisAlignment: CrossAxisAlignment.end,
            children: [
              SizedBox(
                width: 42,
                height: 42,
                child: IconButton(
                  tooltip: 'Вложение',
                  onPressed: connected && !_sendingAttachment
                      ? _showAttachmentMenu
                      : null,
                  icon: _sendingAttachment
                      ? const SizedBox(
                          width: 18,
                          height: 18,
                          child: CircularProgressIndicator(strokeWidth: 2.2),
                        )
                      : Icon(
                          Icons.attach_file_rounded,
                          size: 21,
                          color: connected
                              ? VolnaColors.aqua
                              : VolnaColors.textFaint,
                        ),
                ),
              ),
              Expanded(
                child: TextField(
                  controller: _messageInput,
                  focusNode: _inputFocus,
                  enabled: connected,
                  minLines: 1,
                  maxLines: 4,
                  textInputAction: TextInputAction.send,
                  onChanged: _onComposerChanged,
                  onSubmitted: connected ? (_) => _send() : null,
                  style: const TextStyle(fontSize: 14, height: 1.35),
                  decoration: InputDecoration(
                    hintText: connected
                        ? 'Сообщение…'
                        : 'Отправка доступна после подключения',
                    filled: false,
                    counterText: '',
                    isDense: true,
                    contentPadding: const EdgeInsets.symmetric(
                      horizontal: 13,
                      vertical: 13,
                    ),
                    border: InputBorder.none,
                    enabledBorder: InputBorder.none,
                    focusedBorder: InputBorder.none,
                    disabledBorder: InputBorder.none,
                  ),
                ),
              ),
              const SizedBox(width: 4),
              Tooltip(
                message: 'Отправить',
                child: SizedBox(
                  width: 42,
                  height: 42,
                  child: Material(
                    color: Colors.transparent,
                    borderRadius: BorderRadius.circular(21),
                    child: Ink(
                      decoration: BoxDecoration(
                        borderRadius: BorderRadius.circular(21),
                        gradient: connected && !_sending
                            ? const LinearGradient(
                                begin: Alignment.topLeft,
                                end: Alignment.bottomRight,
                                colors: [
                                  VolnaColors.aquaBright,
                                  VolnaColors.aqua,
                                ],
                              )
                            : const LinearGradient(
                                colors: [
                                  VolnaColors.surfaceSoft,
                                  VolnaColors.surfaceHigh,
                                ],
                              ),
                      ),
                      child: InkWell(
                        borderRadius: BorderRadius.circular(21),
                        onTap: connected && !_sending ? _send : null,
                        child: Center(
                          child: _sending
                              ? const SizedBox(
                                  width: 17,
                                  height: 17,
                                  child: CircularProgressIndicator(
                                    strokeWidth: 2.2,
                                    color: Color(0xFF04141A),
                                  ),
                                )
                              : Icon(
                                  Icons.send_rounded,
                                  size: 20,
                                  color: connected
                                      ? const Color(0xFF04141A)
                                      : VolnaColors.textFaint,
                                ),
                        ),
                      ),
                    ),
                  ),
                ),
              ),
            ],
          ),
        ),
      ],
    );
  }

  Widget _replyComposer(_ChatMessage message) {
    final sender = message.mine
        ? 'Вы'
        : (message.nickname.isEmpty ? 'Участник' : message.nickname);
    final preview = _messagePreview(message);
    return Container(
      padding: const EdgeInsets.fromLTRB(10, 6, 4, 6),
      decoration: BoxDecoration(
        color: VolnaColors.surfaceHigh.withValues(alpha: 0.78),
        borderRadius: BorderRadius.circular(14),
        border: Border.all(color: VolnaColors.aqua.withValues(alpha: 0.28)),
      ),
      child: Row(
        children: [
          Container(
            width: 3,
            height: 34,
            decoration: BoxDecoration(
              color: VolnaColors.aqua,
              borderRadius: BorderRadius.circular(2),
            ),
          ),
          const SizedBox(width: 9),
          Icon(
            _replyKindIcon(message.attachment?.kind ?? message.reply?.kind),
            size: 17,
            color: VolnaColors.aqua,
          ),
          const SizedBox(width: 8),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              mainAxisSize: MainAxisSize.min,
              children: [
                Text(
                  'Ответ: $sender',
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    color: VolnaColors.aqua,
                    fontSize: 11.5,
                    fontWeight: FontWeight.w700,
                  ),
                ),
                const SizedBox(height: 2),
                Text(
                  preview,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    color: VolnaColors.textMuted,
                    fontSize: 12,
                  ),
                ),
              ],
            ),
          ),
          IconButton(
            tooltip: 'Отменить ответ',
            visualDensity: VisualDensity.compact,
            onPressed: _cancelReply,
            icon: const Icon(
              Icons.close_rounded,
              size: 18,
              color: VolnaColors.textMuted,
            ),
          ),
        ],
      ),
    );
  }

  Widget _recordingBar() {
    return Padding(
      padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 4),
      child: Row(
        children: [
          const Icon(Icons.fiber_manual_record_rounded,
              size: 16, color: VolnaColors.coral),
          const SizedBox(width: 8),
          Expanded(
            child: Text(
              'Запись голосового… ${formatDuration(_recordElapsed.inMilliseconds)}',
              style: const TextStyle(
                color: VolnaColors.text,
                fontSize: 13.5,
                fontWeight: FontWeight.w700,
              ),
            ),
          ),
          TextButton(
            onPressed: () => _stopVoiceRecording(send: false),
            child: const Text('Отмена'),
          ),
          const SizedBox(width: 4),
          FilledButton.icon(
            onPressed: () => _stopVoiceRecording(send: true),
            icon: const Icon(Icons.send_rounded, size: 16),
            label: const Text('Отправить'),
          ),
        ],
      ),
    );
  }

  Widget _emptyMessages(String phase) {
    final text = switch (phase) {
      'preparing' => 'Подключение к звонку через VK Teams…',
      'waiting_approval' =>
        'Заявка отправлена. Ждём, пока владелец комнаты подтвердит вход…',
      'connecting' => 'Подтверждение получено, устанавливаем соединение…',
      _ => 'Сообщений пока нет. Напишите первое сообщение.',
    };
    final waiting = phase != 'connected';
    return Center(
      child: Padding(
        padding: const EdgeInsets.all(24),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            Container(
              width: 64,
              height: 64,
              decoration: BoxDecoration(
                shape: BoxShape.circle,
                color: VolnaColors.aqua.withValues(alpha: 0.08),
                border: Border.all(
                  color: VolnaColors.aqua.withValues(alpha: 0.2),
                ),
              ),
              alignment: Alignment.center,
              child: waiting
                  ? const SizedBox(
                      width: 26,
                      height: 26,
                      child: CircularProgressIndicator(strokeWidth: 2.5),
                    )
                  : const Icon(
                      Icons.forum_rounded,
                      size: 28,
                      color: VolnaColors.aqua,
                    ),
            ),
            const SizedBox(height: 14),
            ConstrainedBox(
              constraints: const BoxConstraints(maxWidth: 380),
              child: Text(
                text,
                textAlign: TextAlign.center,
                style: const TextStyle(
                  color: VolnaColors.textMuted,
                  fontSize: 14,
                  height: 1.45,
                ),
              ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _pendingCard(_Snapshot snap) {
    return VolnaCard(
      padding: const EdgeInsets.fromLTRB(14, 14, 14, 10),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Row(
            children: [
              const Icon(
                Icons.how_to_reg_rounded,
                size: 17,
                color: VolnaColors.amber,
              ),
              const SizedBox(width: 8),
              const Expanded(
                child: Text(
                  'Заявки на вход',
                  style: TextStyle(
                    fontSize: 13.5,
                    fontWeight: FontWeight.w800,
                    color: VolnaColors.text,
                  ),
                ),
              ),
              Container(
                padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 2),
                decoration: BoxDecoration(
                  color: VolnaColors.amber.withValues(alpha: 0.15),
                  borderRadius: BorderRadius.circular(20),
                ),
                child: Text(
                  '${snap.pending.length}',
                  style: const TextStyle(
                    fontSize: 12,
                    fontWeight: FontWeight.w800,
                    color: VolnaColors.amber,
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 10),
          Expanded(
            child: snap.pending.isEmpty
                ? const Center(
                    child: Text(
                      'Новых заявок нет',
                      style: TextStyle(
                        color: VolnaColors.textFaint,
                        fontSize: 12.5,
                      ),
                    ),
                  )
                : ListView.separated(
                    padding: EdgeInsets.zero,
                    itemCount: snap.pending.length,
                    separatorBuilder: (_, _) => const SizedBox(height: 8),
                    itemBuilder: (_, index) => _pendingTile(snap.pending[index]),
                  ),
          ),
        ],
      ),
    );
  }

  Widget _pendingTile(_Pending pending) {
    final approveRadius = BorderRadius.circular(10);
    return Container(
      padding: const EdgeInsets.fromLTRB(10, 8, 6, 8),
      decoration: BoxDecoration(
        color: VolnaColors.surfaceHigh.withValues(alpha: 0.66),
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: VolnaColors.strokeSoft),
      ),
      child: Row(
        children: [
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  pending.nickname,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    fontSize: 13,
                    fontWeight: FontWeight.w700,
                    color: VolnaColors.text,
                  ),
                ),
                const SizedBox(height: 2),
                Text(
                  _formatTime(pending.requestedAtMs),
                  style: const TextStyle(
                    fontSize: 11,
                    color: VolnaColors.textFaint,
                  ),
                ),
              ],
            ),
          ),
          IconButton(
            tooltip: 'Отклонить',
            visualDensity: VisualDensity.compact,
            onPressed: () => _reject(pending.instanceId),
            icon: const Icon(
              Icons.close_rounded,
              size: 18,
              color: VolnaColors.coral,
            ),
          ),
          const SizedBox(width: 2),
          Material(
            color: Colors.transparent,
            borderRadius: approveRadius,
            child: Ink(
              decoration: BoxDecoration(
                borderRadius: approveRadius,
                gradient: const LinearGradient(
                  colors: [VolnaColors.aquaBright, VolnaColors.aqua],
                ),
              ),
              child: InkWell(
                borderRadius: approveRadius,
                onTap: () => _approve(pending.instanceId),
                child: const Padding(
                  padding: EdgeInsets.symmetric(horizontal: 10, vertical: 7),
                  child: Text(
                    'Впустить',
                    style: TextStyle(
                      fontSize: 12,
                      fontWeight: FontWeight.w800,
                      color: Color(0xFF04141A),
                    ),
                  ),
                ),
              ),
            ),
          ),
        ],
      ),
    );
  }

  Widget _membersCard(_Snapshot snap) {
    return VolnaCard(
      padding: const EdgeInsets.fromLTRB(14, 14, 14, 8),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Row(
            children: [
              const Icon(
                Icons.groups_rounded,
                size: 18,
                color: VolnaColors.violet,
              ),
              const SizedBox(width: 8),
              const Expanded(
                child: Text(
                  'Участники',
                  style: TextStyle(
                    fontSize: 13.5,
                    fontWeight: FontWeight.w800,
                    color: VolnaColors.text,
                  ),
                ),
              ),
              Text(
                '${snap.members.length}/${snap.maxMembers}',
                style: const TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w800,
                  color: VolnaColors.violet,
                ),
              ),
            ],
          ),
          const SizedBox(height: 8),
          Expanded(
            child: snap.members.isEmpty
                ? const Center(
                    child: Text(
                      'Пока никого',
                      style: TextStyle(
                        color: VolnaColors.textFaint,
                        fontSize: 12.5,
                      ),
                    ),
                  )
                : ListView.builder(
                    padding: EdgeInsets.zero,
                    itemCount: snap.members.length,
                    itemBuilder: (_, index) =>
                        _memberRow(snap, snap.members[index]),
                  ),
          ),
        ],
      ),
    );
  }

  Widget _memberRow(_Snapshot snap, _Member member) {
    final isMe = member.id == snap.memberId;
    final iAmOwner = snap.isOwner;
    final iAmAdmin = snap.members.any(
      (entry) => entry.id == snap.memberId && entry.isAdmin,
    );
    final canRemove = !member.isOwner && !isMe && (iAmOwner || iAmAdmin);
    final canToggleAdmin = iAmOwner && !member.isOwner && !isMe;
    final canTransfer = iAmOwner && !member.isOwner && !isMe;
    final color = volnaAvatarColor(member.id.isEmpty ? member.nickname : member.id);
    final initial = member.nickname.isEmpty
        ? '?'
        : member.nickname.substring(0, 1).toUpperCase();
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: 4),
      child: Row(
        children: [
          _AvatarView(
            avatar: member.avatar ?? '',
            initial: initial,
            color: color,
            size: 28,
          ),
          const SizedBox(width: 9),
          Tooltip(
            message: member.online ? 'в сети' : 'не в сети',
            child: Container(
              width: 8,
              height: 8,
              decoration: BoxDecoration(
                shape: BoxShape.circle,
                color: member.online
                    ? VolnaColors.aqua
                    : VolnaColors.textFaint.withValues(alpha: 0.55),
              ),
            ),
          ),
          const SizedBox(width: 7),
          Expanded(
            child: Text(
              isMe
                  ? '${member.nickname} · вы'
                  : member.online
                      ? member.nickname
                      : '${member.nickname} · не в сети',
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                fontSize: 13,
                fontWeight: isMe ? FontWeight.w700 : FontWeight.w500,
                color: member.online
                    ? VolnaColors.text
                    : VolnaColors.textMuted,
              ),
            ),
          ),
          if (member.isOwner)
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 2),
              decoration: BoxDecoration(
                color: VolnaColors.amber.withValues(alpha: 0.14),
                borderRadius: BorderRadius.circular(20),
              ),
              child: const Text(
                'владелец',
                style: TextStyle(
                  fontSize: 10,
                  fontWeight: FontWeight.w700,
                  color: VolnaColors.amber,
                ),
              ),
            )
          else if (member.isAdmin)
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 2),
              decoration: BoxDecoration(
                color: VolnaColors.violet.withValues(alpha: 0.16),
                borderRadius: BorderRadius.circular(20),
              ),
              child: const Text(
                'админ',
                style: TextStyle(
                  fontSize: 10,
                  fontWeight: FontWeight.w700,
                  color: VolnaColors.violet,
                ),
              ),
            ),
          if (canRemove || canToggleAdmin || canTransfer)
            PopupMenuButton<String>(
              tooltip: 'Действия',
              padding: EdgeInsets.zero,
              icon: const Icon(
                Icons.more_vert_rounded,
                size: 18,
                color: VolnaColors.textFaint,
              ),
              onSelected: (value) {
                if (value == 'remove') {
                  _confirmRemoveMember(member);
                } else if (value == 'admin') {
                  _roomAction('set_admin', member.id, !member.isAdmin);
                } else if (value == 'transfer') {
                  _confirmTransferOwner(member);
                }
              },
              itemBuilder: (_) => [
                if (canToggleAdmin)
                  PopupMenuItem(
                    value: 'admin',
                    child: Text(
                      member.isAdmin ? 'Снять админа' : 'Назначить админом',
                    ),
                  ),
                if (canTransfer)
                  const PopupMenuItem(
                    value: 'transfer',
                    child: Text('Передать владельца'),
                  ),
                if (canRemove)
                  const PopupMenuItem(
                    value: 'remove',
                    child: Text(
                      'Удалить участника',
                      style: TextStyle(color: VolnaColors.coral),
                    ),
                  ),
              ],
            ),
        ],
      ),
    );
  }

  Widget _phaseChip(String phase) {
    final (String label, Color color) = switch (phase) {
      'preparing' => ('подготовка', VolnaColors.violet),
      'waiting_approval' => ('ждёт подтверждения', VolnaColors.amber),
      'connecting' => ('подключение', const Color(0xFF6FB6FF)),
      'connected' => ('на связи', VolnaColors.aqua),
      'failed' => ('ошибка', VolnaColors.coral),
      _ => ('не подключено', VolnaColors.textMuted),
    };
    return VolnaPill(label: label, color: color, dot: true);
  }

  Widget _e2eeChip() {
    return const VolnaPill(
      label: 'E2EE',
      color: VolnaColors.aqua,
      icon: Icons.lock_rounded,
      tooltip:
          'Сквозное шифрование: сообщения шифруются на вашем устройстве '
          'AES-256-GCM с ключом комнаты (X25519). VK и TURN-серверы видят '
          'только зашифрованные пакеты.',
    );
  }
}

// ---------------------------------------------------------------------------
// Пузырь сообщения
// ---------------------------------------------------------------------------

class _MessageBubble extends StatelessWidget {
  const _MessageBubble({
    required this.message,
    this.avatar,
    this.highlight = false,
    this.onCancelAttachment,
  });

  final _ChatMessage message;
  final String? avatar;
  final bool highlight;
  final void Function(String uploadId)? onCancelAttachment;

  @override
  Widget build(BuildContext context) {
    final mine = message.mine;
    final time = _formatTime(message.sentAtMs);
    final sender = message.nickname.isEmpty ? 'Участник' : message.nickname;
    final accent = mine
        ? VolnaColors.aquaBright
        : volnaAvatarColor(
            message.senderId.isEmpty ? message.nickname : message.senderId,
          );
    final initial = sender.isEmpty ? '?' : sender.substring(0, 1).toUpperCase();

    final liquid = volnaLiquidGlass;
    final bubble = Container(
      margin: const EdgeInsets.only(bottom: 8),
      padding: const EdgeInsets.fromLTRB(11, 7, 11, 6),
      constraints: const BoxConstraints(maxWidth: 520),
      decoration: BoxDecoration(
        color: liquid ? null : (mine ? null : const Color(0xFF182835)),
        gradient: liquid
            ? LinearGradient(
                begin: Alignment.topLeft,
                end: Alignment.bottomRight,
                colors: mine
                    ? const [Color(0xE02C82AC), Color(0xE0176080)]
                    : const [Color(0xD0354C6B), Color(0xCC1D2D47)],
              )
            : (mine
                ? const LinearGradient(
                    begin: Alignment.topLeft,
                    end: Alignment.bottomRight,
                    colors: [Color(0xFF1B5878), Color(0xFF13455E)],
                  )
                : null),
        borderRadius: const BorderRadius.only(
          topLeft: Radius.circular(20),
          topRight: Radius.circular(20),
          bottomLeft: Radius.circular(20),
          bottomRight: Radius.circular(7),
        ),
        border: Border.all(
          color: highlight
              ? VolnaColors.aquaBright
              : (liquid
                  ? Colors.white.withValues(alpha: mine ? 0.34 : 0.22)
                  : (mine
                      ? Colors.white.withValues(alpha: 0.08)
                      : VolnaColors.strokeSoft.withValues(alpha: 0.7))),
          width: highlight ? 1.6 : 1,
        ),
        boxShadow: highlight
            ? [
                BoxShadow(
                  color: VolnaColors.aqua.withValues(alpha: 0.38),
                  blurRadius: 22,
                  spreadRadius: -4,
                ),
              ]
            : (liquid
                ? [
                    BoxShadow(
                      color: Colors.black.withValues(alpha: 0.18),
                      blurRadius: 18,
                      spreadRadius: -6,
                      offset: const Offset(0, 8),
                    ),
                    if (mine)
                      BoxShadow(
                        color: VolnaColors.aqua.withValues(alpha: 0.16),
                        blurRadius: 20,
                        spreadRadius: -8,
                      ),
                  ]
                : null),
      ),
      child: Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          if (!mine)
            Text(
              sender,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                fontSize: 12.5,
                fontWeight: FontWeight.w700,
                color: accent,
              ),
            ),
          if (message.reply != null) ...[
            const SizedBox(height: 4),
            _replyQuote(message.reply!, mine: mine),
          ],
          const SizedBox(height: 2),
          if (message.attachment != null) ...[
            _AttachmentView(
              attachment: message.attachment!,
              status: message.status,
              onCancel: message.mine &&
                      message.status == 'sending' &&
                      onCancelAttachment != null
                  ? () => onCancelAttachment!(message.attachment!.id)
                  : null,
            ),
            if (message.text.isNotEmpty) ...[
              const SizedBox(height: 5),
              Text(
                message.text,
                style: const TextStyle(
                  fontSize: 14,
                  height: 1.35,
                  color: VolnaColors.text,
                ),
              ),
            ],
          ] else
            Text(
              message.text,
              style: const TextStyle(
                fontSize: 14,
                height: 1.35,
                color: VolnaColors.text,
              ),
            ),
          const SizedBox(height: 2),
          Align(
            alignment: Alignment.bottomRight,
            child: Row(
              mainAxisSize: MainAxisSize.min,
              children: [
                if (mine && message.status != 'sending') ...[
                  _messageStatusBadge(message.status),
                  const SizedBox(width: 3),
                ],
                if (time.isNotEmpty || message.edited)
                  Text(
                    [
                      if (message.edited) 'изменено',
                      if (time.isNotEmpty) time,
                    ].join(' · '),
                    style: TextStyle(
                      fontSize: 10.5,
                      color: mine
                          ? Colors.white.withValues(alpha: 0.62)
                          : VolnaColors.textFaint,
                    ),
                  ),
              ],
            ),
          ),
        ],
      ),
    );

    if (mine) {
      return Align(alignment: Alignment.centerRight, child: bubble);
    }
    return Padding(
      padding: const EdgeInsets.only(bottom: 4),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.end,
        children: [
          Padding(
            padding: const EdgeInsets.only(right: 7, bottom: 6),
            child: _AvatarView(
              avatar: avatar ?? '',
              initial: initial,
              color: accent,
              size: 28,
            ),
          ),
          Flexible(child: bubble),
        ],
      ),
    );
  }
}

// ---------------------------------------------------------------------------
// Вложения в сообщениях
// ---------------------------------------------------------------------------

Widget _messageStatusBadge(String? status) {
  final (String label, IconData icon, Color color) = switch (status) {
    'sending' => ('Отправляется…', Icons.schedule_rounded, VolnaColors.textFaint),
    'cancelled' => ('Отменено', Icons.block_rounded, VolnaColors.coral),
    'failed' => ('Не отправлено', Icons.error_outline_rounded, VolnaColors.coral),
    'delivered' => ('Доставлено', Icons.done_all_rounded, VolnaColors.textMuted),
    'read' => ('Прочитано', Icons.done_all_rounded, VolnaColors.aquaBright),
    _ => ('Отправлено', Icons.done_rounded, VolnaColors.aqua),
  };
  return Tooltip(
    message: label,
    child: Icon(icon, size: 15, color: color),
  );
}

IconData _replyKindIcon(String? kind) {
  return switch (kind) {
    'image' => Icons.image_rounded,
    'video' => Icons.videocam_rounded,
    'voice' => Icons.mic_rounded,
    'file' => Icons.insert_drive_file_rounded,
    _ => Icons.chat_bubble_outline_rounded,
  };
}

String _messagePreview(_ChatMessage message) {
  final text = message.text.trim().replaceAll(RegExp(r'\s+'), ' ');
  if (text.isNotEmpty) return _truncatePreview(text);
  final kind = message.attachment?.kind;
  return switch (kind) {
    'image' => 'Фото',
    'video' => 'Видео',
    'voice' => 'Голосовое сообщение',
    'file' => 'Файл',
    _ => 'Сообщение',
  };
}

String _truncatePreview(String text) {
  const max = 120;
  if (text.length <= max) return text;
  return '${text.substring(0, max)}…';
}

Widget _replyQuote(_ChatReply reply, {required bool mine}) {
  final accent = mine ? VolnaColors.aquaBright : VolnaColors.violet;
  final sender = reply.nickname.isEmpty ? 'Участник' : reply.nickname;
  return Container(
    width: double.infinity,
    padding: const EdgeInsets.fromLTRB(8, 5, 8, 5),
    decoration: BoxDecoration(
      color: Colors.black.withValues(alpha: 0.16),
      borderRadius: BorderRadius.circular(8),
      border: Border(
        left: BorderSide(color: accent, width: 3),
      ),
    ),
    child: Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        Icon(_replyKindIcon(reply.kind), size: 14, color: accent),
        const SizedBox(width: 6),
        Flexible(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            mainAxisSize: MainAxisSize.min,
            children: [
              Text(
                sender,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: TextStyle(
                  color: accent,
                  fontSize: 11,
                  fontWeight: FontWeight.w700,
                ),
              ),
              Text(
                reply.preview,
                maxLines: 2,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  color: VolnaColors.textMuted,
                  fontSize: 11.5,
                  height: 1.25,
                ),
              ),
            ],
          ),
        ),
      ],
    ),
  );
}

class _AttachmentView extends StatelessWidget {
  const _AttachmentView({
    required this.attachment,
    required this.status,
    this.onCancel,
  });

  final _ChatAttachment attachment;
  final String? status;
  final VoidCallback? onCancel;

  @override
  Widget build(BuildContext context) {
    switch (attachment.kind) {
      case 'image':
        return _ImageAttachment(
          attachment: attachment,
          status: status,
          onCancel: onCancel,
        );
      case 'voice':
        return _VoiceAttachmentPlayer(
          attachment: attachment,
          status: status,
          onCancel: onCancel,
        );
      case 'video':
        return _VideoAttachment(
          attachment: attachment,
          status: status,
          onCancel: onCancel,
        );
      default:
        return _FileAttachmentCard(
          attachment: attachment,
          isVideo: false,
          status: status,
          onCancel: onCancel,
        );
    }
  }
}

Widget _cancelledAttachmentCard(_ChatAttachment attachment) {
  return Container(
    width: 250,
    padding: const EdgeInsets.all(10),
    decoration: BoxDecoration(
      color: VolnaColors.surfaceHigh.withValues(alpha: 0.45),
      borderRadius: BorderRadius.circular(12),
      border: Border.all(color: VolnaColors.strokeSoft),
    ),
    child: Row(
      children: [
        const Icon(Icons.block_rounded, color: VolnaColors.coral, size: 22),
        const SizedBox(width: 9),
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                attachment.name,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  fontSize: 12.5,
                  fontWeight: FontWeight.w700,
                  color: VolnaColors.textMuted,
                ),
              ),
              const SizedBox(height: 2),
              const Text(
                'Отправка отменена',
                style: TextStyle(fontSize: 11, color: VolnaColors.coral),
              ),
            ],
          ),
        ),
      ],
    ),
  );
}

Widget _cancelUploadButton(VoidCallback? onCancel) {
  if (onCancel == null) return const SizedBox.shrink();
  return Material(
    color: Colors.black.withValues(alpha: 0.55),
    shape: const CircleBorder(),
    child: InkWell(
      customBorder: const CircleBorder(),
      onTap: onCancel,
      child: const Padding(
        padding: EdgeInsets.all(5),
        child: Icon(Icons.close_rounded, size: 16, color: Colors.white),
      ),
    ),
  );
}

Widget _uploadProgressLine(_ChatAttachment attachment) {
  return ClipRRect(
    borderRadius: BorderRadius.circular(4),
    child: LinearProgressIndicator(
      value: attachment.progress > 0 ? attachment.progress : null,
      minHeight: 4,
      backgroundColor: VolnaColors.surfaceSoft,
      color: VolnaColors.aqua,
    ),
  );
}

Widget _attachmentProgress(_ChatAttachment attachment, String label) {
  final percent = (attachment.progress * 100).round();
  return Container(
    width: 240,
    padding: const EdgeInsets.all(12),
    decoration: BoxDecoration(
      color: VolnaColors.surfaceHigh.withValues(alpha: 0.7),
      borderRadius: BorderRadius.circular(12),
      border: Border.all(color: VolnaColors.strokeSoft),
    ),
    child: Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Row(
          children: [
            const SizedBox(
              width: 16,
              height: 16,
              child: CircularProgressIndicator(strokeWidth: 2),
            ),
            const SizedBox(width: 8),
            Expanded(
              child: Text(
                label,
                style: const TextStyle(fontSize: 12, color: VolnaColors.text),
              ),
            ),
          ],
        ),
        const SizedBox(height: 8),
        ClipRRect(
          borderRadius: BorderRadius.circular(4),
          child: LinearProgressIndicator(
            value: attachment.chunks > 1 ? attachment.progress : null,
            minHeight: 4,
            backgroundColor: VolnaColors.surfaceSoft,
            color: VolnaColors.aqua,
          ),
        ),
        const SizedBox(height: 5),
        Text(
          '${attachment.received}/${attachment.chunks} частей · $percent%',
          style: const TextStyle(fontSize: 10.5, color: VolnaColors.textFaint),
        ),
      ],
    ),
  );
}

class _QrScannerPage extends StatefulWidget {
  const _QrScannerPage();

  @override
  State<_QrScannerPage> createState() => _QrScannerPageState();
}

class _QrScannerPageState extends State<_QrScannerPage> {
  bool _done = false;

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      backgroundColor: Colors.black,
      appBar: AppBar(
        title: const Text('Сканировать QR-код'),
        backgroundColor: Colors.black,
        foregroundColor: Colors.white,
      ),
      body: MobileScanner(
        onDetect: (capture) {
          if (_done) return;
          final raw = capture.barcodes.isEmpty
              ? null
              : capture.barcodes.first.rawValue;
          if (raw == null || raw.trim().isEmpty) return;
          _done = true;
          Navigator.pop(context, raw.trim());
        },
        errorBuilder: (context, error) => Center(
          child: Padding(
            padding: const EdgeInsets.all(24),
            child: Text(
              'Не удалось открыть камеру: ${error.errorCode.name}.\n'
              'Разрешите доступ к камере в настройках или вставьте '
              'текст приглашения вручную.',
              textAlign: TextAlign.center,
              style: const TextStyle(color: Colors.white70, height: 1.45),
            ),
          ),
        ),
      ),
    );
  }
}

class _GroupCallOverlay extends StatelessWidget {
  const _GroupCallOverlay({required this.controller, this.snapshot});

  final GroupCallController controller;
  final _Snapshot? snapshot;

  _Member? _member(String id) {
    for (final member in snapshot?.members ?? const <_Member>[]) {
      if (member.id == id) return member;
    }
    return null;
  }

  String _name(String id) {
    final member = _member(id);
    if (member != null && member.nickname.trim().isNotEmpty) {
      return member.nickname.trim();
    }
    if (id == snapshot?.memberId) {
      return (snapshot?.nickname ?? '').trim().isEmpty
          ? 'Вы'
          : '${snapshot!.nickname} (вы)';
    }
    return 'Участник';
  }

  String _avatar(String id) => _member(id)?.avatar ?? '';

  @override
  Widget build(BuildContext context) {
    final call = controller.state;
    final incoming = call.phase == GroupCallPhase.incoming;
    final ids = call.participants.toList()..sort();
    if (incoming && ids.isEmpty) ids.add(call.hostId);
    final hostName = _name(call.hostId);
    final title = incoming ? hostName : 'Групповой звонок';
    final subtitle = incoming
        ? 'Входящий групповой звонок'
        : 'Участников: ${call.participants.length}';
    return Material(
      color: const Color(0xFF071219),
      child: Container(
        decoration: const BoxDecoration(
          gradient: LinearGradient(
            begin: Alignment.topCenter,
            end: Alignment.bottomCenter,
            colors: [Color(0xFF0D2633), Color(0xFF071219)],
          ),
        ),
        child: SafeArea(
          child: Padding(
            padding: const EdgeInsets.symmetric(horizontal: 20, vertical: 28),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                const SizedBox(height: 12),
                if (incoming)
                  Center(
                    child: _AvatarView(
                      avatar: _avatar(call.hostId),
                      initial: hostName.isEmpty
                          ? '?'
                          : hostName.substring(0, 1).toUpperCase(),
                      color: VolnaColors.aqua,
                      size: 118,
                    ),
                  )
                else
                  Expanded(
                    child: Center(
                      child: SingleChildScrollView(
                        child: Wrap(
                          spacing: 18,
                          runSpacing: 18,
                          alignment: WrapAlignment.center,
                          children: [
                            for (final id in ids)
                              SizedBox(
                                width: 88,
                                child: Column(
                                  mainAxisSize: MainAxisSize.min,
                                  children: [
                                    _AvatarView(
                                      avatar: _avatar(id),
                                      initial: _name(id).isEmpty
                                          ? '?'
                                          : _name(id)
                                              .substring(0, 1)
                                              .toUpperCase(),
                                      color: VolnaColors.aqua,
                                      size: 64,
                                    ),
                                    const SizedBox(height: 6),
                                    Text(
                                      _name(id),
                                      maxLines: 1,
                                      overflow: TextOverflow.ellipsis,
                                      textAlign: TextAlign.center,
                                      style: const TextStyle(
                                        color: VolnaColors.textMuted,
                                        fontSize: 11.5,
                                        fontWeight: FontWeight.w600,
                                      ),
                                    ),
                                  ],
                                ),
                              ),
                          ],
                        ),
                      ),
                    ),
                  ),
                if (incoming) ...[
                  const SizedBox(height: 20),
                  Text(
                    title,
                    textAlign: TextAlign.center,
                    style: const TextStyle(
                      color: VolnaColors.text,
                      fontSize: 24,
                      fontWeight: FontWeight.w800,
                    ),
                  ),
                ],
                const SizedBox(height: 8),
                Text(
                  subtitle,
                  textAlign: TextAlign.center,
                  style: const TextStyle(
                    color: VolnaColors.textMuted,
                    fontSize: 15,
                    fontWeight: FontWeight.w600,
                  ),
                ),
                if (incoming) const Spacer(),
                const SizedBox(height: 14),
                const Text(
                  'Групповой голосовой звонок · WebRTC',
                  textAlign: TextAlign.center,
                  style: TextStyle(color: VolnaColors.textFaint, fontSize: 11.5),
                ),
                const SizedBox(height: 20),
                if (incoming)
                  Row(
                    mainAxisAlignment: MainAxisAlignment.spaceEvenly,
                    children: [
                      _button(
                        icon: Icons.call_end_rounded,
                        label: 'Отклонить',
                        color: VolnaColors.coral,
                        onTap: () => unawaited(controller.declineCall()),
                      ),
                      _button(
                        icon: Icons.call_rounded,
                        label: 'Принять',
                        color: VolnaColors.aqua,
                        onTap: () => unawaited(controller.acceptCall()),
                      ),
                    ],
                  )
                else
                  Row(
                    mainAxisAlignment: MainAxisAlignment.spaceEvenly,
                    children: [
                      _button(
                        icon: call.muted
                            ? Icons.mic_off_rounded
                            : Icons.mic_rounded,
                        label: call.muted ? 'Вкл. микрофон' : 'Микрофон',
                        color: call.muted
                            ? VolnaColors.amber
                            : VolnaColors.surfaceHigh,
                        iconColor: VolnaColors.text,
                        onTap: () => unawaited(controller.toggleMute()),
                      ),
                      _button(
                        icon: Icons.call_end_rounded,
                        label: 'Завершить',
                        color: VolnaColors.coral,
                        onTap: () => unawaited(controller.hangUp()),
                      ),
                      _button(
                        icon: call.speaker
                            ? Icons.volume_up_rounded
                            : Icons.volume_down_rounded,
                        label: 'Динамик',
                        color: call.speaker
                            ? VolnaColors.aqua
                            : VolnaColors.surfaceHigh,
                        iconColor: VolnaColors.text,
                        onTap: () => unawaited(controller.toggleSpeaker()),
                      ),
                    ],
                  ),
                const SizedBox(height: 18),
              ],
            ),
          ),
        ),
      ),
    );
  }

  Widget _button({
    required IconData icon,
    required String label,
    required Color color,
    required VoidCallback onTap,
    Color iconColor = const Color(0xFF06151B),
  }) {
    return Column(
      mainAxisSize: MainAxisSize.min,
      children: [
        Material(
          color: color,
          shape: const CircleBorder(),
          child: InkWell(
            customBorder: const CircleBorder(),
            onTap: onTap,
            child: SizedBox(
              width: 64,
              height: 64,
              child: Icon(icon, size: 28, color: iconColor),
            ),
          ),
        ),
        const SizedBox(height: 8),
        Text(
          label,
          style: const TextStyle(color: VolnaColors.textMuted, fontSize: 12),
        ),
      ],
    );
  }
}

class _AnimatedMessage extends StatefulWidget {
  const _AnimatedMessage({super.key, required this.child});

  final Widget child;

  @override
  State<_AnimatedMessage> createState() => _AnimatedMessageState();
}

class _AnimatedMessageState extends State<_AnimatedMessage>
    with SingleTickerProviderStateMixin {
  late final AnimationController _controller;
  late final Animation<double> _opacity;
  late final Animation<Offset> _slide;

  @override
  void initState() {
    super.initState();
    _controller = AnimationController(
      vsync: this,
      duration: const Duration(milliseconds: 230),
    )..forward();
    final curved = CurvedAnimation(
      parent: _controller,
      curve: Curves.easeOutCubic,
    );
    _opacity = curved;
    _slide = Tween<Offset>(
      begin: const Offset(0, 0.06),
      end: Offset.zero,
    ).animate(curved);
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return FadeTransition(
      opacity: _opacity,
      child: SlideTransition(position: _slide, child: widget.child),
    );
  }
}

class _SwipeToReply extends StatefulWidget {
  const _SwipeToReply({
    required this.child,
    required this.enabled,
    this.onReply,
  });

  final Widget child;
  final bool enabled;
  final VoidCallback? onReply;

  @override
  State<_SwipeToReply> createState() => _SwipeToReplyState();
}

class _SwipeToReplyState extends State<_SwipeToReply> {
  static const double _maxDrag = 84;
  static const double _threshold = 54;
  double _drag = 0;
  bool _dragging = false;

  void _onUpdate(DragUpdateDetails details) {
    if (!widget.enabled) return;
    final next = (_drag - details.delta.dx).clamp(0.0, _maxDrag);
    if (next == _drag) return;
    setState(() {
      _dragging = true;
      _drag = next;
    });
  }

  void _onEnd(DragEndDetails details) {
    if (!widget.enabled) return;
    final velocity = details.primaryVelocity ?? 0;
    final triggered =
        _drag >= _threshold || (velocity < -650 && _drag > 20);
    if (triggered) {
      HapticFeedback.mediumImpact();
      widget.onReply?.call();
    }
    setState(() {
      _dragging = false;
      _drag = 0;
    });
  }

  @override
  Widget build(BuildContext context) {
    final progress = (_drag / _threshold).clamp(0.0, 1.0);
    return Stack(
      clipBehavior: Clip.none,
      children: [
        if (progress > 0)
          Positioned(
            right: 12,
            top: 0,
            bottom: 8,
            child: Center(
              child: Opacity(
                opacity: progress,
                child: Transform.scale(
                  scale: 0.65 + progress * 0.35,
                  child: Container(
                    width: 36,
                    height: 36,
                    decoration: BoxDecoration(
                      shape: BoxShape.circle,
                      color: VolnaColors.aqua.withValues(alpha: 0.18),
                      border: Border.all(
                        color: VolnaColors.aqua.withValues(alpha: 0.45),
                      ),
                    ),
                    child: const Icon(
                      Icons.reply_rounded,
                      size: 19,
                      color: VolnaColors.aqua,
                    ),
                  ),
                ),
              ),
            ),
          ),
        GestureDetector(
          behavior: HitTestBehavior.opaque,
          onHorizontalDragUpdate: _onUpdate,
          onHorizontalDragEnd: _onEnd,
          onHorizontalDragCancel: () {
            if (_drag != 0) setState(() => _drag = 0);
          },
          child: TweenAnimationBuilder<double>(
            tween: Tween<double>(begin: 0, end: _drag),
            duration:
                _dragging ? Duration.zero : const Duration(milliseconds: 220),
            curve: Curves.easeOutCubic,
            builder: (context, value, child) => Transform.translate(
              offset: Offset(-value, 0),
              child: child,
            ),
            child: widget.child,
          ),
        ),
      ],
    );
  }
}

class _CallOverlay extends StatefulWidget {
  const _CallOverlay({required this.controller, this.snapshot});

  final VoiceCallController controller;
  final _Snapshot? snapshot;

  @override
  State<_CallOverlay> createState() => _CallOverlayState();
}

class _CallOverlayState extends State<_CallOverlay> {
  Timer? _timer;

  @override
  void initState() {
    super.initState();
    _timer = Timer.periodic(const Duration(seconds: 1), (_) {
      if (mounted) setState(() {});
    });
  }

  @override
  void dispose() {
    _timer?.cancel();
    super.dispose();
  }

  String _duration(DateTime? since) {
    if (since == null) return '';
    final elapsed = DateTime.now().difference(since);
    final total = elapsed.inSeconds < 0 ? 0 : elapsed.inSeconds;
    final minutes = total ~/ 60;
    final seconds = total % 60;
    if (minutes >= 60) {
      final hours = minutes ~/ 60;
      return '${_two(hours)}:${_two(minutes % 60)}:${_two(seconds)}';
    }
    return '${_two(minutes)}:${_two(seconds)}';
  }

  @override
  Widget build(BuildContext context) {
    final call = widget.controller.state;
    final snap = widget.snapshot;
    _Member? peer;
    if (snap != null) {
      for (final member in snap.members) {
        if (member.id == call.peerId) {
          peer = member;
          break;
        }
      }
    }
    final meta = snap?.roomId == null ? null : ProfileStore.personal[snap!.roomId];
    final name = (peer?.nickname ?? '').trim().isNotEmpty
        ? peer!.nickname.trim()
        : (call.peerName.trim().isNotEmpty
            ? call.peerName.trim()
            : (meta?.title.trim().isNotEmpty == true
                ? meta!.title.trim()
                : 'Собеседник'));
    final avatar = (peer?.avatar ?? '').isNotEmpty
        ? peer!.avatar!
        : (meta?.avatar ?? '');
    final videoActive = call.video && call.phase != CallPhase.incoming;
    final hasRemoteVideo = widget.controller.remoteRenderer.srcObject != null;
    final subtitle = switch (call.phase) {
      CallPhase.incoming => call.video ? 'Входящий видеозвонок' : 'Входящий звонок',
      CallPhase.outgoing => call.video ? 'Видеовызов…' : 'Вызов…',
      CallPhase.connecting => 'Соединение…',
      CallPhase.active => _duration(call.connectedAt),
      CallPhase.idle => '',
    };
    final gradientBackground = Container(
      decoration: const BoxDecoration(
        gradient: LinearGradient(
          begin: Alignment.topCenter,
          end: Alignment.bottomCenter,
          colors: [Color(0xFF0D2633), Color(0xFF071219)],
        ),
      ),
    );
    return Material(
      color: const Color(0xFF071219),
      child: Stack(
        fit: StackFit.expand,
        children: [
          if (videoActive)
            Container(
              color: Colors.black,
              alignment: Alignment.center,
              child: hasRemoteVideo
                  ? RTCVideoView(
                      widget.controller.remoteRenderer,
                      objectFit: RTCVideoViewObjectFit.RTCVideoViewObjectFitCover,
                      mirror: false,
                    )
                  : Column(
                      mainAxisSize: MainAxisSize.min,
                      children: [
                        _AvatarView(
                          avatar: avatar,
                          initial: name.isEmpty
                              ? '?'
                              : name.substring(0, 1).toUpperCase(),
                          color: VolnaColors.aqua,
                          size: 112,
                        ),
                        const SizedBox(height: 14),
                        Text(
                          name,
                          style: const TextStyle(
                            color: VolnaColors.text,
                            fontSize: 20,
                            fontWeight: FontWeight.w800,
                          ),
                        ),
                      ],
                    ),
            )
          else
            gradientBackground,
          if (videoActive)
            IgnorePointer(
              child: DecoratedBox(
                decoration: BoxDecoration(
                  gradient: LinearGradient(
                    begin: Alignment.topCenter,
                    end: Alignment.bottomCenter,
                    colors: [
                      Colors.black.withValues(alpha: 0.35),
                      Colors.transparent,
                      Colors.black.withValues(alpha: 0.72),
                    ],
                    stops: const [0.0, 0.4, 1.0],
                  ),
                ),
              ),
            ),
          SafeArea(
            child: Padding(
              padding: const EdgeInsets.symmetric(horizontal: 24, vertical: 28),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  SizedBox(height: videoActive ? 8 : 24),
                  if (!videoActive) ...[
                    Center(
                      child: _AvatarView(
                        avatar: avatar,
                        initial: name.isEmpty
                            ? '?'
                            : name.substring(0, 1).toUpperCase(),
                        color: VolnaColors.aqua,
                        size: 118,
                      ),
                    ),
                    const SizedBox(height: 20),
                  ],
                  Text(
                    name,
                    textAlign: TextAlign.center,
                    style: const TextStyle(
                      color: VolnaColors.text,
                      fontSize: 24,
                      fontWeight: FontWeight.w800,
                      shadows: [Shadow(color: Colors.black54, blurRadius: 12)],
                    ),
                  ),
                  const SizedBox(height: 8),
                  Text(
                    subtitle,
                    textAlign: TextAlign.center,
                    style: TextStyle(
                      color: call.phase == CallPhase.active
                          ? VolnaColors.aqua
                          : VolnaColors.textMuted,
                      fontSize: 15,
                      fontWeight: FontWeight.w600,
                      shadows: const [Shadow(color: Colors.black54, blurRadius: 10)],
                    ),
                  ),
                  const Spacer(),
                  Text(
                    call.video
                        ? 'Видеозвонок · сквозное шифрование WebRTC'
                        : 'Голосовой звонок · сквозное шифрование WebRTC',
                    textAlign: TextAlign.center,
                    style: const TextStyle(
                      color: VolnaColors.textFaint,
                      fontSize: 11.5,
                    ),
                  ),
                  const SizedBox(height: 22),
                  if (call.phase == CallPhase.incoming)
                    Row(
                      mainAxisAlignment: MainAxisAlignment.spaceEvenly,
                      children: [
                        _callButton(
                          icon: Icons.call_end_rounded,
                          label: 'Отклонить',
                          color: VolnaColors.coral,
                          onTap: () => unawaited(widget.controller.declineCall()),
                        ),
                        _callButton(
                          icon: call.video
                              ? Icons.videocam_rounded
                              : Icons.call_rounded,
                          label: 'Принять',
                          color: VolnaColors.aqua,
                          onTap: () => unawaited(widget.controller.acceptCall()),
                        ),
                      ],
                    )
                  else
                    Row(
                      mainAxisAlignment: MainAxisAlignment.spaceEvenly,
                      children: [
                        _callButton(
                          icon: call.muted
                              ? Icons.mic_off_rounded
                              : Icons.mic_rounded,
                          label: call.muted ? 'Вкл. микрофон' : 'Микрофон',
                          color: call.muted
                              ? VolnaColors.amber
                              : VolnaColors.surfaceHigh,
                          iconColor: VolnaColors.text,
                          onTap: () => unawaited(widget.controller.toggleMute()),
                        ),
                        if (videoActive)
                          _callButton(
                            icon: call.cameraOn
                                ? Icons.videocam_rounded
                                : Icons.videocam_off_rounded,
                            label: 'Камера',
                            color: call.cameraOn
                                ? VolnaColors.aqua
                                : VolnaColors.surfaceHigh,
                            iconColor: call.cameraOn
                                ? const Color(0xFF06151B)
                                : VolnaColors.text,
                            onTap: () =>
                                unawaited(widget.controller.toggleCamera()),
                          ),
                        _callButton(
                          icon: Icons.call_end_rounded,
                          label: 'Завершить',
                          color: VolnaColors.coral,
                          onTap: () => unawaited(widget.controller.hangUp()),
                        ),
                        _callButton(
                          icon: call.speaker
                              ? Icons.volume_up_rounded
                              : Icons.volume_down_rounded,
                          label: 'Динамик',
                          color: call.speaker
                              ? VolnaColors.aqua
                              : VolnaColors.surfaceHigh,
                          iconColor: VolnaColors.text,
                          onTap: () =>
                              unawaited(widget.controller.toggleSpeaker()),
                        ),
                      ],
                    ),
                  const SizedBox(height: 18),
                ],
              ),
            ),
          ),
          if (videoActive && call.cameraOn && widget.controller.localRenderer.srcObject != null)
            Positioned(
              top: 0,
              right: 12,
              child: SafeArea(
                child: Padding(
                  padding: const EdgeInsets.only(top: 8),
                  child: ClipRRect(
                    borderRadius: BorderRadius.circular(16),
                    child: SizedBox(
                      width: 104,
                      height: 148,
                      child: RTCVideoView(
                        widget.controller.localRenderer,
                        objectFit:
                            RTCVideoViewObjectFit.RTCVideoViewObjectFitCover,
                        mirror: true,
                      ),
                    ),
                  ),
                ),
              ),
            ),
        ],
      ),
    );
  }

  Widget _callButton({
    required IconData icon,
    required String label,
    required Color color,
    required VoidCallback onTap,
    Color iconColor = const Color(0xFF06151B),
  }) {
    return Column(
      mainAxisSize: MainAxisSize.min,
      children: [
        Material(
          color: color,
          shape: const CircleBorder(),
          child: InkWell(
            customBorder: const CircleBorder(),
            onTap: onTap,
            child: SizedBox(
              width: 64,
              height: 64,
              child: Icon(icon, size: 28, color: iconColor),
            ),
          ),
        ),
        const SizedBox(height: 8),
        Text(
          label,
          style: const TextStyle(color: VolnaColors.textMuted, fontSize: 12),
        ),
      ],
    );
  }
}

class _AvatarView extends StatelessWidget {
  const _AvatarView({
    required this.avatar,
    required this.initial,
    required this.color,
    this.size = 32,
  });

  final String avatar;
  final String initial;
  final Color color;
  final double size;

  @override
  Widget build(BuildContext context) {
    Uint8List? bytes;
    if (avatar.trim().isNotEmpty) {
      try {
        bytes = base64Decode(avatar.trim());
      } catch (_) {
        bytes = null;
      }
    }
    final fallback = Container(
      width: size,
      height: size,
      decoration: BoxDecoration(
        shape: BoxShape.circle,
        color: color.withValues(alpha: 0.16),
        border: Border.all(color: color.withValues(alpha: 0.35)),
      ),
      alignment: Alignment.center,
      child: Text(
        initial,
        style: TextStyle(
          fontSize: size * 0.42,
          fontWeight: FontWeight.w800,
          color: color,
        ),
      ),
    );
    if (bytes == null || bytes.isEmpty) return fallback;
    return ClipOval(
      child: Image.memory(
        bytes,
        width: size,
        height: size,
        fit: BoxFit.cover,
        gaplessPlayback: true,
        errorBuilder: (_, _, _) => fallback,
      ),
    );
  }
}

class _LocalImage extends StatefulWidget {
  const _LocalImage({
    required this.path,
    this.width,
    this.height,
    this.fit = BoxFit.cover,
  });

  final String path;
  final double? width;
  final double? height;
  final BoxFit fit;

  @override
  State<_LocalImage> createState() => _LocalImageState();
}

class _LocalImageState extends State<_LocalImage> {
  Future<Uint8List>? _future;

  @override
  void initState() {
    super.initState();
    _load();
  }

  @override
  void didUpdateWidget(covariant _LocalImage oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.path != widget.path) _load();
  }

  void _load() {
    _future = File(widget.path).readAsBytes();
  }

  Widget _broken() => Container(
        width: widget.width ?? 260,
        height: widget.height ?? 140,
        color: VolnaColors.surfaceSoft,
        alignment: Alignment.center,
        child: const Icon(
          Icons.broken_image_rounded,
          color: VolnaColors.textFaint,
          size: 36,
        ),
      );

  @override
  Widget build(BuildContext context) {
    return FutureBuilder<Uint8List>(
      future: _future,
      builder: (context, snapshot) {
        if (snapshot.hasError) return _broken();
        final data = snapshot.data;
        if (data == null || data.isEmpty) {
          return SizedBox(
            width: widget.width ?? 80,
            height: widget.height ?? 80,
            child: const Center(
              child: SizedBox(
                width: 22,
                height: 22,
                child: CircularProgressIndicator(strokeWidth: 2.2),
              ),
            ),
          );
        }
        return Image.memory(
          data,
          width: widget.width,
          height: widget.height,
          fit: widget.fit,
          gaplessPlayback: true,
          errorBuilder: (_, _, _) => _broken(),
        );
      },
    );
  }
}

class _ImageAttachment extends StatelessWidget {
  const _ImageAttachment({
    required this.attachment,
    required this.status,
    this.onCancel,
  });

  final _ChatAttachment attachment;
  final String? status;
  final VoidCallback? onCancel;

  @override
  Widget build(BuildContext context) {
    if (attachment.cancelled) return _cancelledAttachmentCard(attachment);
    final path = attachment.path;
    if (path == null) {
      return _attachmentProgress(attachment, 'Загрузка изображения…');
    }
    final sending = status == 'sending';
    final preview = ClipRRect(
      borderRadius: BorderRadius.circular(10),
      child: _LocalImage(
        path: path,
        width: 260,
        height: 190,
        fit: BoxFit.cover,
      ),
    );
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Stack(
          children: [
            sending
                ? preview
                : GestureDetector(
                    onTap: () => showDialog<void>(
                      context: context,
                      builder: (dialogContext) => Dialog(
                        backgroundColor: Colors.black,
                        insetPadding: const EdgeInsets.all(12),
                        child: Stack(
                          children: [
                            InteractiveViewer(
                              child: Center(
                                child: _LocalImage(
                                  path: path,
                                  fit: BoxFit.contain,
                                ),
                              ),
                            ),
                            Positioned(
                              right: 4,
                              top: 4,
                              child: Row(
                                children: [
                                  IconButton(
                                    tooltip: 'Сохранить в галерею',
                                    icon: const Icon(
                                      Icons.download_rounded,
                                      color: Colors.white,
                                    ),
                                    onPressed: () => _saveAttachment(
                                      dialogContext,
                                      attachment,
                                    ),
                                  ),
                                  IconButton(
                                    tooltip: 'Закрыть',
                                    icon: const Icon(
                                      Icons.close_rounded,
                                      color: Colors.white,
                                    ),
                                    onPressed: () =>
                                        Navigator.pop(dialogContext),
                                  ),
                                ],
                              ),
                            ),
                          ],
                        ),
                      ),
                    ),
                    child: preview,
                  ),
            if (sending)
              Positioned(
                left: 0,
                right: 0,
                bottom: 0,
                child: Container(
                  padding: const EdgeInsets.fromLTRB(8, 18, 8, 6),
                  decoration: BoxDecoration(
                    borderRadius: const BorderRadius.vertical(
                      bottom: Radius.circular(10),
                    ),
                    gradient: LinearGradient(
                      begin: Alignment.topCenter,
                      end: Alignment.bottomCenter,
                      colors: [
                        Colors.transparent,
                        Colors.black.withValues(alpha: 0.7),
                      ],
                    ),
                  ),
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      _uploadProgressLine(attachment),
                      const SizedBox(height: 4),
                      Text(
                        'Отправка… ${(attachment.progress * 100).round()}%',
                        style: const TextStyle(
                          fontSize: 10.5,
                          color: Colors.white,
                          fontWeight: FontWeight.w600,
                        ),
                      ),
                    ],
                  ),
                ),
              ),
            if (sending)
              Positioned(
                right: 6,
                top: 6,
                child: _cancelUploadButton(onCancel),
              ),
          ],
        ),
        const SizedBox(height: 4),
        Text(
          '${attachment.name} · ${formatBytes(attachment.size)}',
          maxLines: 1,
          overflow: TextOverflow.ellipsis,
          style: const TextStyle(fontSize: 11, color: VolnaColors.textFaint),
        ),
      ],
    );
  }
}

void _showSnack(BuildContext context, String text) {
  ScaffoldMessenger.maybeOf(context)?.showSnackBar(
    SnackBar(content: Text(text)),
  );
}

Future<void> _saveAttachment(
  BuildContext context,
  _ChatAttachment attachment,
) async {
  final path = attachment.path;
  if (path == null || path.isEmpty) {
    _showSnack(context, 'Вложение ещё не готово');
    return;
  }
  try {
    final message = await MediaTools.saveAttachment(
      path: path,
      name: attachment.name,
      mime: attachment.mime,
      kind: attachment.kind,
    );
    if (message != null && context.mounted) {
      _showSnack(context, message);
    }
  } catch (error) {
    if (context.mounted) {
      _showSnack(context, 'Не удалось сохранить: ${_cleanError(error)}');
    }
  }
}

Future<void> _openAttachment(BuildContext context, String path) async {
  try {
    final result = await OpenFilex.open(path);
    if (result.type != ResultType.done && context.mounted) {
      ScaffoldMessenger.maybeOf(context)?.showSnackBar(
        SnackBar(content: Text('Не удалось открыть файл: ${result.message}')),
      );
    }
  } catch (error) {
    if (context.mounted) {
      ScaffoldMessenger.maybeOf(context)?.showSnackBar(
        SnackBar(content: Text('Не удалось открыть файл: $error')),
      );
    }
  }
}

String _fileExtension(String name) {
  final dot = name.lastIndexOf('.');
  if (dot < 0 || dot + 1 >= name.length) return '';
  final ext = name.substring(dot + 1).toUpperCase();
  return ext.length > 5 ? ext.substring(0, 5) : ext;
}

bool _isTextDocument(String name, String mime) {
  final lowerMime = mime.toLowerCase();
  if (lowerMime.startsWith('text/') ||
      lowerMime == 'application/json' ||
      lowerMime == 'application/xml') {
    return true;
  }
  const exts = {
    'txt',
    'md',
    'csv',
    'json',
    'log',
    'xml',
    'yaml',
    'yml',
    'ini',
    'cfg',
    'dart',
    'js',
    'ts',
    'py',
    'kt',
    'rs',
    'html',
    'css',
    'sql',
  };
  return exts.contains(_fileExtension(name).toLowerCase());
}

Color _fileAccent(String ext, String mime) {
  if (mime.startsWith('image/')) return VolnaColors.aqua;
  if (mime.startsWith('video/')) return VolnaColors.violet;
  if (mime.startsWith('audio/')) return VolnaColors.coral;
  switch (ext) {
    case 'PDF':
      return const Color(0xFFE2574C);
    case 'ZIP':
    case 'RAR':
    case '7Z':
    case 'GZ':
      return VolnaColors.violet;
    case 'DOC':
    case 'DOCX':
    case 'RTF':
    case 'ODT':
      return const Color(0xFF5B9BFF);
    case 'XLS':
    case 'XLSX':
    case 'CSV':
      return const Color(0xFF44B678);
    case 'PPT':
    case 'PPTX':
      return VolnaColors.amber;
    case 'TXT':
    case 'MD':
    case 'JSON':
    case 'XML':
    case 'LOG':
      return VolnaColors.aqua;
    default:
      return VolnaColors.amber;
  }
}

class _TextFilePreview extends StatelessWidget {
  const _TextFilePreview({required this.path});

  final String path;

  Future<String?> _load() async {
    try {
      final file = File(path);
      final bytes = await file
          .openRead(0, 1400)
          .fold<List<int>>(<int>[], (acc, chunk) => acc..addAll(chunk));
      final text = utf8
          .decode(bytes, allowMalformed: true)
          .replaceAll('\r\n', '\n')
          .replaceAll(RegExp(r'[\x00-\x08\x0B\x0C\x0E-\x1F]'), '');
      return text
          .split('\n')
          .take(6)
          .join('\n')
          .trim();
    } catch (_) {
      return null;
    }
  }

  @override
  Widget build(BuildContext context) {
    return FutureBuilder<String?>(
      future: _load(),
      builder: (context, snapshot) {
        final text = snapshot.data;
        if (text == null || text.isEmpty) return const SizedBox.shrink();
        return Container(
          width: double.infinity,
          padding: const EdgeInsets.all(8),
          decoration: BoxDecoration(
            color: Colors.black.withValues(alpha: 0.22),
            borderRadius: BorderRadius.circular(8),
          ),
          child: Text(
            text,
            maxLines: 6,
            overflow: TextOverflow.ellipsis,
            style: const TextStyle(
              fontSize: 11,
              height: 1.35,
              color: VolnaColors.textMuted,
              fontFamily: 'monospace',
            ),
          ),
        );
      },
    );
  }
}

class _VideoThumb extends StatefulWidget {
  const _VideoThumb({
    required this.path,
    this.width,
    this.height,
    this.fit = BoxFit.cover,
    this.showPlay = false,
    this.large = false,
  });

  final String path;
  final double? width;
  final double? height;
  final BoxFit fit;
  final bool showPlay;
  final bool large;

  @override
  State<_VideoThumb> createState() => _VideoThumbState();
}

class _VideoThumbState extends State<_VideoThumb> {
  Future<Uint8List?>? _future;

  @override
  void initState() {
    super.initState();
    _future = MediaTools.videoThumbnail(widget.path);
  }

  @override
  void didUpdateWidget(covariant _VideoThumb oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.path != widget.path) {
      _future = MediaTools.videoThumbnail(widget.path);
    }
  }

  @override
  Widget build(BuildContext context) {
    final fill = widget.width == null && widget.height == null;
    final width = widget.width ?? (fill ? double.infinity : null);
    final height = widget.height ?? (fill ? double.infinity : null);
    return FutureBuilder<Uint8List?>(
      future: _future,
      builder: (context, snapshot) {
        final data = snapshot.data;
        Widget content;
        if (data != null && data.isNotEmpty) {
          content = Image.memory(
            data,
            width: width,
            height: height,
            fit: widget.fit,
            gaplessPlayback: true,
            errorBuilder: (_, _, _) => _placeholder(false, width, height),
          );
        } else {
          content = _placeholder(
            snapshot.connectionState == ConnectionState.waiting,
            width,
            height,
          );
        }
        if (widget.showPlay) {
          content = Stack(
            alignment: Alignment.center,
            children: [
              content,
              Container(
                padding: EdgeInsets.all(widget.large ? 12 : 8),
                decoration: BoxDecoration(
                  color: Colors.black.withValues(alpha: 0.55),
                  shape: BoxShape.circle,
                ),
                child: Icon(
                  Icons.play_arrow_rounded,
                  color: Colors.white,
                  size: widget.large ? 40 : 26,
                ),
              ),
            ],
          );
        }
        if (fill) return SizedBox.expand(child: content);
        return content;
      },
    );
  }

  Widget _placeholder(bool loading, double? width, double? height) {
    return Container(
      width: width,
      height: height,
      constraints: widget.width == null && widget.height == null
          ? const BoxConstraints.expand()
          : null,
      color: VolnaColors.surfaceSoft,
      alignment: Alignment.center,
      child: loading
          ? SizedBox(
              width: widget.large ? 34 : 22,
              height: widget.large ? 34 : 22,
              child: const CircularProgressIndicator(strokeWidth: 2),
            )
          : Icon(
              Icons.movie_rounded,
              color: VolnaColors.textFaint,
              size: widget.large ? 64 : 34,
            ),
    );
  }
}

class _VideoAttachment extends StatelessWidget {
  const _VideoAttachment({
    required this.attachment,
    required this.status,
    this.onCancel,
  });

  final _ChatAttachment attachment;
  final String? status;
  final VoidCallback? onCancel;

  @override
  Widget build(BuildContext context) {
    if (attachment.cancelled) return _cancelledAttachmentCard(attachment);
    final path = attachment.path;
    if (path == null) {
      return _attachmentProgress(attachment, 'Загрузка видео…');
    }
    final sending = status == 'sending';
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Stack(
          children: [
            ClipRRect(
              borderRadius: BorderRadius.circular(10),
              child: GestureDetector(
                onTap: sending ? null : () => _openVideoPreview(context, attachment),
                child: _VideoThumb(
                  path: path,
                  width: 260,
                  height: 165,
                  fit: BoxFit.cover,
                  showPlay: true,
                ),
              ),
            ),
            if (sending)
              Positioned(
                left: 0,
                right: 0,
                bottom: 0,
                child: Container(
                  padding: const EdgeInsets.fromLTRB(8, 18, 8, 6),
                  decoration: BoxDecoration(
                    borderRadius: const BorderRadius.vertical(
                      bottom: Radius.circular(10),
                    ),
                    gradient: LinearGradient(
                      begin: Alignment.topCenter,
                      end: Alignment.bottomCenter,
                      colors: [
                        Colors.transparent,
                        Colors.black.withValues(alpha: 0.7),
                      ],
                    ),
                  ),
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      _uploadProgressLine(attachment),
                      const SizedBox(height: 4),
                      Text(
                        'Отправка… ${(attachment.progress * 100).round()}%',
                        style: const TextStyle(
                          fontSize: 10.5,
                          color: Colors.white,
                          fontWeight: FontWeight.w600,
                        ),
                      ),
                    ],
                  ),
                ),
              ),
            if (sending)
              Positioned(
                right: 6,
                top: 6,
                child: _cancelUploadButton(onCancel),
              ),
          ],
        ),
        const SizedBox(height: 4),
        Text(
          '${attachment.name} · ${formatBytes(attachment.size)}',
          maxLines: 1,
          overflow: TextOverflow.ellipsis,
          style: const TextStyle(fontSize: 11, color: VolnaColors.textFaint),
        ),
        if (!attachment.complete || sending) ...[
          const SizedBox(height: 6),
          _uploadProgressLine(attachment),
        ] else
          Row(
            mainAxisAlignment: MainAxisAlignment.end,
            children: [
              TextButton.icon(
                onPressed: () => _saveAttachment(context, attachment),
                icon: const Icon(Icons.download_rounded, size: 16),
                label: const Text('Сохранить'),
              ),
              TextButton.icon(
                onPressed: () => _openAttachment(context, path),
                icon: const Icon(Icons.play_circle_rounded, size: 16),
                label: const Text('Открыть'),
              ),
            ],
          ),
      ],
    );
  }
}

Future<void> _openVideoPreview(
  BuildContext context,
  _ChatAttachment attachment,
) async {
  final path = attachment.path;
  if (path == null) return;
  await showDialog<void>(
    context: context,
    barrierColor: Colors.black.withValues(alpha: 0.86),
    builder: (ctx) => Dialog(
      backgroundColor: Colors.black,
      insetPadding: const EdgeInsets.all(12),
      child: Stack(
        children: [
          Padding(
            padding: const EdgeInsets.fromLTRB(8, 8, 8, 58),
            child: Center(
              child: _VideoThumb(
                path: path,
                fit: BoxFit.contain,
                showPlay: true,
                large: true,
              ),
            ),
          ),
          Positioned(
            right: 4,
            top: 4,
            child: Row(
              children: [
                IconButton(
                  tooltip: 'Сохранить',
                  onPressed: () => _saveAttachment(ctx, attachment),
                  icon: const Icon(
                    Icons.download_rounded,
                    color: Colors.white,
                  ),
                ),
                IconButton(
                  tooltip: 'Закрыть',
                  onPressed: () => Navigator.pop(ctx),
                  icon: const Icon(Icons.close_rounded, color: Colors.white),
                ),
              ],
            ),
          ),
          Positioned(
            left: 12,
            right: 12,
            bottom: 10,
            child: Row(
              mainAxisAlignment: MainAxisAlignment.center,
              children: [
                FilledButton.icon(
                  onPressed: () => _openAttachment(ctx, path),
                  icon: const Icon(Icons.play_arrow_rounded, size: 18),
                  label: const Text('Смотреть'),
                ),
                const SizedBox(width: 10),
                OutlinedButton.icon(
                  onPressed: () => _saveAttachment(ctx, attachment),
                  icon: const Icon(Icons.download_rounded, size: 17),
                  label: const Text('В галерею'),
                  style: OutlinedButton.styleFrom(
                    foregroundColor: Colors.white,
                    side: const BorderSide(color: Colors.white54),
                  ),
                ),
              ],
            ),
          ),
        ],
      ),
    ),
  );
}

class _FileAttachmentCard extends StatelessWidget {
  const _FileAttachmentCard({
    required this.attachment,
    required this.isVideo,
    required this.status,
    this.onCancel,
  });

  final _ChatAttachment attachment;
  final bool isVideo;
  final String? status;
  final VoidCallback? onCancel;

  @override
  Widget build(BuildContext context) {
    if (attachment.cancelled) return _cancelledAttachmentCard(attachment);
    final path = attachment.path;
    final sending = status == 'sending';
    final ext = _fileExtension(attachment.name);
    final color = _fileAccent(ext, attachment.mime);
    final kindLabel = isVideo
        ? 'Видео'
        : ext.isNotEmpty
            ? 'Документ $ext'
            : 'Файл';
    final isText = _isTextDocument(attachment.name, attachment.mime);
    final ready = !sending && attachment.complete && path != null;
    return Container(
      width: 260,
      padding: const EdgeInsets.all(10),
      decoration: BoxDecoration(
        color: VolnaColors.surfaceHigh.withValues(alpha: 0.65),
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: VolnaColors.strokeSoft),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Container(
                width: 42,
                height: 42,
                decoration: BoxDecoration(
                  color: color.withValues(alpha: 0.14),
                  borderRadius: BorderRadius.circular(10),
                ),
                alignment: Alignment.center,
                child: ext.isEmpty
                    ? Icon(
                        isVideo
                            ? Icons.movie_rounded
                            : Icons.insert_drive_file_rounded,
                        color: color,
                        size: 21,
                      )
                    : Text(
                        ext,
                        style: TextStyle(
                          color: color,
                          fontSize: ext.length > 4 ? 9.5 : 11,
                          fontWeight: FontWeight.w800,
                        ),
                      ),
              ),
              const SizedBox(width: 9),
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      attachment.name,
                      maxLines: 2,
                      overflow: TextOverflow.ellipsis,
                      style: const TextStyle(
                        fontSize: 12.5,
                        fontWeight: FontWeight.w700,
                        color: VolnaColors.text,
                      ),
                    ),
                    const SizedBox(height: 2),
                    Text(
                      '$kindLabel · ${formatBytes(attachment.size)}'
                      '${sending ? ' · отправка ${(attachment.progress * 100).round()}%' : (attachment.complete ? '' : ' · загрузка ${(attachment.progress * 100).round()}%')}',
                      style: const TextStyle(
                        fontSize: 10.5,
                        color: VolnaColors.textFaint,
                      ),
                    ),
                  ],
                ),
              ),
              if (sending) ...[
                const SizedBox(width: 4),
                _cancelUploadButton(onCancel),
              ],
            ],
          ),
          if (ready && isText) ...[
            const SizedBox(height: 8),
            _TextFilePreview(path: path),
          ],
          if (!attachment.complete || sending) ...[
            const SizedBox(height: 8),
            _uploadProgressLine(attachment),
          ] else if (path != null) ...[
            const SizedBox(height: 4),
            Row(
              mainAxisAlignment: MainAxisAlignment.end,
              children: [
                TextButton.icon(
                  onPressed: () => _saveAttachment(context, attachment),
                  icon: const Icon(Icons.download_rounded, size: 16),
                  label: const Text('Сохранить'),
                ),
                TextButton.icon(
                  onPressed: () => _openAttachment(context, path),
                  icon: Icon(
                    isVideo
                        ? Icons.play_circle_rounded
                        : Icons.open_in_new_rounded,
                    size: 16,
                  ),
                  label: Text(isVideo ? 'Открыть видео' : 'Открыть'),
                ),
              ],
            ),
          ],
        ],
      ),
    );
  }
}

class _VoiceAttachmentPlayer extends StatefulWidget {
  const _VoiceAttachmentPlayer({
    required this.attachment,
    required this.status,
    this.onCancel,
  });

  final _ChatAttachment attachment;
  final String? status;
  final VoidCallback? onCancel;

  @override
  State<_VoiceAttachmentPlayer> createState() => _VoiceAttachmentPlayerState();
}

class _VoiceAttachmentPlayerState extends State<_VoiceAttachmentPlayer> {
  final AudioPlayer _player = AudioPlayer();
  bool _playing = false;

  @override
  void initState() {
    super.initState();
    _player.onPlayerComplete.listen((_) {
      if (mounted) setState(() => _playing = false);
    });
  }

  @override
  void dispose() {
    unawaited(_player.dispose());
    super.dispose();
  }

  Future<void> _toggle() async {
    final path = widget.attachment.path;
    if (path == null) return;
    try {
      if (_playing) {
        await _player.stop();
        if (mounted) setState(() => _playing = false);
      } else {
        await _player.play(DeviceFileSource(path));
        if (mounted) setState(() => _playing = true);
      }
    } catch (error) {
      if (mounted) {
        setState(() => _playing = false);
        ScaffoldMessenger.maybeOf(context)?.showSnackBar(
          SnackBar(content: Text('Не удалось воспроизвести: $error')),
        );
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    final attachment = widget.attachment;
    if (attachment.cancelled) return _cancelledAttachmentCard(attachment);
    final path = attachment.path;
    if (path == null) {
      return _attachmentProgress(attachment, 'Загрузка голосового…');
    }
    final sending = widget.status == 'sending';
    return Container(
      width: 250,
      padding: const EdgeInsets.fromLTRB(8, 8, 10, 8),
      decoration: BoxDecoration(
        color: VolnaColors.surfaceHigh.withValues(alpha: 0.65),
        borderRadius: BorderRadius.circular(14),
        border: Border.all(color: VolnaColors.strokeSoft),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Row(
            children: [
              SizedBox(
                width: 40,
                height: 40,
                child: Material(
                  color: VolnaColors.aqua.withValues(alpha: 0.16),
                  shape: const CircleBorder(),
                  child: IconButton(
                    padding: EdgeInsets.zero,
                    tooltip: _playing ? 'Остановить' : 'Слушать',
                    onPressed: _toggle,
                    icon: Icon(
                      _playing
                          ? Icons.stop_rounded
                          : Icons.play_arrow_rounded,
                      color: VolnaColors.aquaBright,
                      size: 23,
                    ),
                  ),
                ),
              ),
              const SizedBox(width: 8),
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    const Text(
                      'Голосовое сообщение',
                      style: TextStyle(
                        fontSize: 12.5,
                        fontWeight: FontWeight.w700,
                        color: VolnaColors.text,
                      ),
                    ),
                    const SizedBox(height: 2),
                    Text(
                      attachment.durationMs > 0
                          ? formatDuration(attachment.durationMs)
                          : formatBytes(attachment.size),
                      style: const TextStyle(
                        fontSize: 11,
                        color: VolnaColors.textFaint,
                      ),
                    ),
                  ],
                ),
              ),
              if (sending) ...[
                const SizedBox(width: 4),
                _cancelUploadButton(widget.onCancel),
              ],
            ],
          ),
          if (sending) ...[
            const SizedBox(height: 8),
            _uploadProgressLine(attachment),
            const SizedBox(height: 3),
            Text(
              'Отправка… ${(attachment.progress * 100).round()}%',
              style: const TextStyle(
                fontSize: 10.5,
                color: VolnaColors.textFaint,
              ),
            ),
          ],
        ],
      ),
    );
  }
}

// ---------------------------------------------------------------------------
// Вспомогательные функции и модели данных (совпадают с JSON ядра)
// ---------------------------------------------------------------------------

int _asInt(Object? value, [int fallback = 0]) {
  if (value is int) return value;
  if (value is num) return value.toInt();
  if (value is String) return int.tryParse(value) ?? fallback;
  return fallback;
}

/// Код комнаты — идентификатор звонка из ссылки
/// `https://vk.com/<...>/call/join/<код>` (или хвост ссылки).
/// По коду ядро само строит каноническую ссылку vk.com/call/join/<код>.
String roomCodeFromLink(String link) {
  final trimmed = link.trim().replaceAll(RegExp(r'/+$'), '');
  if (trimmed.isEmpty) return '';
  final slash = trimmed.lastIndexOf('/');
  return slash >= 0 ? trimmed.substring(slash + 1) : trimmed;
}

class _InviteData {
  const _InviteData({
    required this.link,
    this.password,
    this.nickname,
    this.personal = false,
  });

  final String link;
  final String? password;
  final String? nickname;
  final bool personal;
}

_InviteData? _parseInviteText(String raw) {
  final text = raw.trim();
  if (text.isEmpty) return null;
  String? link;
  String? code;
  String? password;
  String? nickname;
  var personal = false;
  for (final rawLine in text.split('\n')) {
    final line = rawLine.trim();
    final lower = line.toLowerCase();
    String? afterColon() {
      final index = line.indexOf(':');
      if (index < 0) return null;
      return line.substring(index + 1).trim();
    }

    if (lower.startsWith('ссылка')) {
      final value = afterColon();
      if (value != null && value.isNotEmpty) link = value;
    } else if (lower.startsWith('код комнаты') || lower.startsWith('код:')) {
      final value = afterColon();
      if (value != null && value.isNotEmpty) code = value;
    } else if (lower.startsWith('пароль')) {
      final value = afterColon();
      if (value != null && value.isNotEmpty) password = value;
    } else if (lower.startsWith('ник')) {
      final value = afterColon();
      if (value != null && value.isNotEmpty) nickname = value;
    } else if (lower.startsWith('тип')) {
      if (lower.contains('личн')) personal = true;
    }
  }
  link ??= code;
  if (link == null) {
    final urlMatch = RegExp(r'https?://[^\s]+').firstMatch(text);
    if (urlMatch != null) {
      link = urlMatch.group(0);
    } else if (!text.contains('\n') && !text.contains(' ')) {
      link = text;
    }
  }
  if (link == null || link.isEmpty) return null;
  if (personal &&
      link.contains('/') &&
      !link.startsWith('http://') &&
      !link.startsWith('https://')) {
    link = 'https://$link';
  }
  return _InviteData(
    link: link,
    password: password,
    nickname: nickname,
    personal: personal,
  );
}

String mimeFromFileName(String name, String kind) {
  final dot = name.lastIndexOf('.');
  final ext = dot >= 0 && dot + 1 < name.length
      ? name.substring(dot + 1).toLowerCase()
      : '';
  const types = <String, String>{
    'jpg': 'image/jpeg',
    'jpeg': 'image/jpeg',
    'png': 'image/png',
    'gif': 'image/gif',
    'webp': 'image/webp',
    'bmp': 'image/bmp',
    'mp4': 'video/mp4',
    'm4v': 'video/mp4',
    'mov': 'video/quicktime',
    'webm': 'video/webm',
    'mp3': 'audio/mpeg',
    'm4a': 'audio/mp4',
    'ogg': 'audio/ogg',
    'opus': 'audio/ogg',
    'wav': 'audio/wav',
    'pdf': 'application/pdf',
    'txt': 'text/plain',
    'zip': 'application/zip',
  };
  return types[ext] ??
      switch (kind) {
        'image' => 'image/jpeg',
        'video' => 'video/mp4',
        'voice' => 'audio/wav',
        _ => 'application/octet-stream',
      };
}

String formatBytes(int bytes) {
  if (bytes >= 1024 * 1024) {
    return '${(bytes / (1024 * 1024)).toStringAsFixed(1)} МБ';
  }
  if (bytes >= 1024) {
    return '${(bytes / 1024).toStringAsFixed(0)} КБ';
  }
  return '$bytes Б';
}

String formatDuration(int ms) {
  final total = (ms / 1000).round();
  final minutes = total ~/ 60;
  final seconds = total % 60;
  return '$minutes:${seconds.toString().padLeft(2, '0')}';
}

String _cleanError(Object error) {
  var text = error.toString().trim();
  const prefixes = ['AnyhowException: ', 'AnyhowException(', 'Exception: '];
  for (final prefix in prefixes) {
    if (text.startsWith(prefix)) {
      text = text.substring(prefix.length);
      if (prefix.endsWith('(') && text.endsWith(')')) {
        text = text.substring(0, text.length - 1);
      }
      break;
    }
  }
  return text.isEmpty ? 'Неизвестная ошибка' : text;
}

String _two(int value) => value.toString().padLeft(2, '0');

String _formatTime(int ms) {
  if (ms <= 0) return '';
  final dt = DateTime.fromMillisecondsSinceEpoch(ms);
  final now = DateTime.now();
  final hm = '${_two(dt.hour)}:${_two(dt.minute)}';
  if (dt.year == now.year && dt.month == now.month && dt.day == now.day) {
    return hm;
  }
  return '${_two(dt.day)}.${_two(dt.month)} $hm';
}

String _formatListTime(int ms) {
  if (ms <= 0) return '';
  final dt = DateTime.fromMillisecondsSinceEpoch(ms);
  final now = DateTime.now();
  if (dt.year == now.year && dt.month == now.month && dt.day == now.day) {
    return '${_two(dt.hour)}:${_two(dt.minute)}';
  }
  return '${_two(dt.day)}.${_two(dt.month)}';
}

class _Snapshot {
  const _Snapshot({
    required this.revision,
    required this.phase,
    required this.role,
    required this.roomId,
    required this.link,
    required this.nickname,
    required this.memberId,
    required this.ownerId,
    required this.ownerNickname,
    required this.members,
    required this.maxMembers,
    required this.canApprove,
    required this.ownerless,
    required this.typing,
    required this.pinnedIds,
    required this.callSignals,
    required this.turnUsername,
    required this.turnPassword,
    required this.turnServers,
    required this.pending,
    required this.messages,
    required this.status,
    required this.error,
  });

  final int revision;
  final String phase;
  final String? role;
  final String? roomId;
  final String? link;
  final String? nickname;
  final String? memberId;
  final String? ownerId;
  final String? ownerNickname;
  final List<_Member> members;
  final int maxMembers;
  final bool canApprove;
  final bool ownerless;
  final List<String> typing;
  final List<String> pinnedIds;
  final List<_CallSignal> callSignals;
  final String? turnUsername;
  final String? turnPassword;
  final List<String> turnServers;
  final List<_Pending> pending;
  final List<_ChatMessage> messages;
  final String? status;
  final String? error;

  bool get isOwner => role == 'owner';

  factory _Snapshot.fromJson(Map<String, dynamic> json) {
    return _Snapshot(
      revision: _asInt(json['revision']),
      phase: json['phase'] as String? ?? 'idle',
      role: json['role'] as String?,
      roomId: json['room_id'] as String?,
      link: json['link'] as String?,
      nickname: json['nickname'] as String?,
      memberId: json['member_id'] as String?,
      ownerId: json['owner_id'] as String?,
      ownerNickname: json['owner_nickname'] as String?,
      members: ((json['members'] as List<dynamic>?) ?? const <dynamic>[])
          .whereType<Map<String, dynamic>>()
          .map(_Member.fromJson)
          .toList(),
      maxMembers: _asInt(json['max_members'], 20),
      canApprove: json['can_approve'] as bool? ?? false,
      ownerless: json['ownerless'] as bool? ?? false,
      typing: ((json['typing'] as List<dynamic>?) ?? const <dynamic>[])
          .whereType<String>()
          .toList(),
      pinnedIds: ((json['pinned_ids'] as List<dynamic>?) ?? const <dynamic>[])
          .whereType<String>()
          .toList(),
      callSignals: ((json['call_signals'] as List<dynamic>?) ?? const <dynamic>[])
          .whereType<Map<String, dynamic>>()
          .map(_CallSignal.fromJson)
          .toList(),
      turnUsername: json['turn_username'] as String?,
      turnPassword: json['turn_password'] as String?,
      turnServers: ((json['turn_servers'] as List<dynamic>?) ?? const <dynamic>[])
          .whereType<String>()
          .toList(),
      pending: ((json['pending'] as List<dynamic>?) ?? const <dynamic>[])
          .whereType<Map<String, dynamic>>()
          .map(_Pending.fromJson)
          .toList(),
      messages: ((json['messages'] as List<dynamic>?) ?? const <dynamic>[])
          .whereType<Map<String, dynamic>>()
          .map(_ChatMessage.fromJson)
          .toList(),
      status: json['status'] as String?,
      error: json['error'] as String?,
    );
  }
}

class _PendingForward {
  const _PendingForward({
    required this.roomId,
    required this.fromNick,
    required this.text,
    this.bytes,
    this.kind,
    this.name,
    this.mime,
    this.durationMs = 0,
  });

  final String roomId;
  final String fromNick;
  final String text;
  final Uint8List? bytes;
  final String? kind;
  final String? name;
  final String? mime;
  final int durationMs;
}

class _CallSignal {
  const _CallSignal({required this.id, required this.fromId, required this.data});

  final int id;
  final String fromId;
  final String data;

  factory _CallSignal.fromJson(Map<String, dynamic> json) {
    return _CallSignal(
      id: _asInt(json['id']),
      fromId: json['from_id'] as String? ?? '',
      data: json['data'] as String? ?? '',
    );
  }
}

class _Member {
  const _Member({
    required this.id,
    required this.nickname,
    required this.isOwner,
    this.isAdmin = false,
    this.online = true,
    this.avatar,
    this.bio,
  });

  final String id;
  final String nickname;
  final bool isOwner;
  final bool isAdmin;
  final bool online;
  final String? avatar;
  final String? bio;

  factory _Member.fromJson(Map<String, dynamic> json) {
    return _Member(
      id: json['id'] as String? ?? '',
      nickname: json['nickname'] as String? ?? '',
      isOwner: json['is_owner'] as bool? ?? false,
      isAdmin: json['is_admin'] as bool? ?? false,
      online: json['online'] as bool? ?? true,
      avatar: json['avatar'] as String?,
      bio: json['bio'] as String?,
    );
  }
}

class _Pending {
  const _Pending({
    required this.instanceId,
    required this.nickname,
    required this.requestedAtMs,
  });

  final String instanceId;
  final String nickname;
  final int requestedAtMs;

  factory _Pending.fromJson(Map<String, dynamic> json) {
    return _Pending(
      instanceId: json['instance_id'] as String? ?? '',
      nickname: json['nickname'] as String? ?? '',
      requestedAtMs: _asInt(json['requested_at_ms']),
    );
  }
}

class _ChatAttachment {
  const _ChatAttachment({
    required this.id,
    required this.kind,
    required this.name,
    required this.mime,
    required this.size,
    required this.durationMs,
    required this.complete,
    required this.cancelled,
    required this.path,
    required this.received,
    required this.chunks,
  });

  final String id;
  final String kind;
  final String name;
  final String mime;
  final int size;
  final int durationMs;
  final bool complete;
  final bool cancelled;
  final String? path;
  final int received;
  final int chunks;

  double get progress =>
      chunks <= 0 ? 0 : (received / chunks).clamp(0.0, 1.0).toDouble();

  factory _ChatAttachment.fromJson(Map<String, dynamic> json) {
    return _ChatAttachment(
      id: json['id'] as String? ?? '',
      kind: json['kind'] as String? ?? 'file',
      name: json['name'] as String? ?? 'Файл',
      mime: json['mime'] as String? ?? 'application/octet-stream',
      size: _asInt(json['size']),
      durationMs: _asInt(json['duration_ms']),
      complete: json['complete'] as bool? ?? false,
      cancelled: json['cancelled'] as bool? ?? false,
      path: json['path'] as String?,
      received: _asInt(json['received']),
      chunks: _asInt(json['chunks'], 1),
    );
  }
}

class _ChatMessage {
  const _ChatMessage({
    this.id = '',
    required this.senderId,
    required this.nickname,
    required this.text,
    required this.sentAtMs,
    required this.mine,
    this.attachment,
    this.reply,
    this.status,
    this.edited = false,
  });

  final String id;
  final String senderId;
  final String nickname;
  final String text;
  final int sentAtMs;
  final bool mine;
  final _ChatAttachment? attachment;
  final _ChatReply? reply;
  final String? status;
  final bool edited;

  factory _ChatMessage.fromJson(Map<String, dynamic> json) {
    final rawAttachment = json['attachment'];
    final rawReply = json['reply'];
    return _ChatMessage(
      id: json['id'] as String? ?? '',
      senderId: json['sender_id'] as String? ?? '',
      nickname: json['nickname'] as String? ?? '',
      text: json['text'] as String? ?? '',
      sentAtMs: _asInt(json['sent_at_ms']),
      mine: json['mine'] as bool? ?? false,
      attachment: rawAttachment is Map<String, dynamic>
          ? _ChatAttachment.fromJson(rawAttachment)
          : null,
      reply: rawReply is Map<String, dynamic>
          ? _ChatReply.fromJson(rawReply)
          : null,
      status: json['status'] as String?,
      edited: json['edited'] as bool? ?? false,
    );
  }
}

class _ChatReply {
  const _ChatReply({
    required this.senderId,
    required this.nickname,
    required this.preview,
    this.kind,
  });

  final String senderId;
  final String nickname;
  final String preview;
  final String? kind;

  factory _ChatReply.fromJson(Map<String, dynamic> json) {
    return _ChatReply(
      senderId: json['sender_id'] as String? ?? '',
      nickname: json['nickname'] as String? ?? '',
      preview: json['preview'] as String? ?? '',
      kind: json['kind'] as String?,
    );
  }
}

class _SavedRoom {
  const _SavedRoom({
    required this.roomId,
    required this.link,
    required this.role,
    required this.nickname,
    required this.memberId,
    required this.updatedAtMs,
    required this.messages,
  });

  final String roomId;
  final String link;
  final String role;
  final String nickname;
  final String memberId;
  final int updatedAtMs;
  final int messages;

  factory _SavedRoom.fromJson(Map<String, dynamic> json) {
    return _SavedRoom(
      roomId: json['room_id'] as String? ?? '',
      link: json['link'] as String? ?? '',
      role: json['role'] as String? ?? 'guest',
      nickname: json['nickname'] as String? ?? '',
      memberId: json['member_id'] as String? ?? '',
      updatedAtMs: _asInt(json['updated_at_ms']),
      messages: _asInt(json['messages']),
    );
  }
}
