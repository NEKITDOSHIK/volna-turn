import 'dart:async';
import 'dart:convert';

// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../services/rust_bridge.dart';
import '../services/vk_auth.dart';
import '../src/rust/api/chat.dart';
import '../theme/volna_theme.dart';
import '../widgets/volna_ui.dart';

/// «Волна»: комнаты поверх VK-звонка.
///
/// Экран совмещает лобби (создание и вход в комнату, сохранённые истории)
/// и активную сессию (заявки владельцу, участники, сообщения).
class ChatScreen extends StatefulWidget {
  const ChatScreen({super.key});

  @override
  State<ChatScreen> createState() => _ChatScreenState();
}

class _ChatScreenState extends State<ChatScreen> {
  final ScrollController _scroll = ScrollController();
  final TextEditingController _messageInput = TextEditingController();
  final TextEditingController _createNickname = TextEditingController();
  final TextEditingController _createPassword = TextEditingController();
  final TextEditingController _createLink = TextEditingController();
  final TextEditingController _joinLink = TextEditingController();
  final TextEditingController _joinNickname = TextEditingController();
  final TextEditingController _joinPassword = TextEditingController();

  Timer? _pollTimer;
  bool _rustReady = false;
  bool _rustFailed = false;
  String _bootError = '';
  bool _polling = false;
  bool _busy = false;
  bool _sending = false;
  bool _vkBusy = false;
  bool _vkLoggedIn = false;
  bool _showCreatePassword = false;
  bool _showJoinPassword = false;
  int _formTab = 0;
  int _compactTab = 0;
  int _revision = 0;
  _Snapshot? _snapshot;
  List<_SavedRoom> _savedRooms = const <_SavedRoom>[];
  bool _savedLoading = true;
  String _scrollKey = '';

  @override
  void initState() {
    super.initState();
    unawaited(_boot());
  }

  @override
  void dispose() {
    _pollTimer?.cancel();
    _scroll.dispose();
    _messageInput.dispose();
    _createNickname.dispose();
    _createPassword.dispose();
    _createLink.dispose();
    _joinLink.dispose();
    _joinNickname.dispose();
    _joinPassword.dispose();
    super.dispose();
  }

  Future<void> _boot() async {
    await RustBridge.ensureReady();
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
    await _poll();
    if (!mounted) return;
    _pollTimer?.cancel();
    _pollTimer = Timer.periodic(
      const Duration(milliseconds: 300),
      (_) => unawaited(_poll()),
    );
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
      final wasIdle = (_snapshot?.phase ?? 'idle') == 'idle';
      final nowIdle = snap.phase == 'idle';
      setState(() {
        _revision = snap.revision;
        _snapshot = snap;
        if (nowIdle) _compactTab = 0;
      });
      if (nowIdle) _scrollKey = '';
      if (wasIdle != nowIdle) unawaited(_refreshSavedRooms());
      _maybeScroll(snap);
    } catch (_) {
      // Временная ошибка опроса: следующий тик повторит попытку.
    } finally {
      _polling = false;
    }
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
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted || !_scroll.hasClients) return;
      _scroll.jumpTo(_scroll.position.maxScrollExtent);
    });
  }

  // -------------------------------------------------------------------------
  // Аккаунт VK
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
          'Сохранённый токен VK будет удалён с этого устройства. '
          'Чтобы снова создавать комнаты и подключаться к ним, понадобится '
          'повторный вход в VK. Активная комната продолжит работать до отключения.',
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

  Future<String?> _ensureVkToken() async {
    final existing = await VkAuth.get();
    if (existing != null && existing.trim().isNotEmpty) {
      return existing.trim();
    }
    if (!mounted) return null;
    final accepted = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Нужен вход в VK'),
        content: const Text(
          'С декабря 2026 VK отключил анонимное подключение к звонкам '
          '(ошибка 960), поэтому комнаты работают только через ваш аккаунт VK. '
          'Войти сейчас?',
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

  Future<void> _createRoom() async {
    if (_busy) return;
    final nickname = _createNickname.text.trim();
    final password = _createPassword.text;
    final link = _createLink.text.trim();
    if (nickname.isEmpty) {
      _showMessage('Введите ник');
      return;
    }
    if (password.length < 4) {
      _showMessage('Пароль должен быть не короче 4 символов');
      return;
    }
    final token = await _ensureVkToken();
    if (token == null || !mounted) return;
    setState(() => _busy = true);
    try {
      await chatCreateRoom(
        accessToken: token,
        link: link.isEmpty ? null : link,
        nickname: nickname,
        password: password,
      );
      _createPassword.clear();
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _joinRoom() async {
    if (_busy) return;
    final link = _joinLink.text.trim();
    final nickname = _joinNickname.text.trim();
    final password = _joinPassword.text;
    if (link.isEmpty) {
      _showMessage('Вставьте ссылку на VK-звонок');
      return;
    }
    if (nickname.isEmpty) {
      _showMessage('Введите ник');
      return;
    }
    if (password.length < 4) {
      _showMessage('Пароль должен быть не короче 4 символов');
      return;
    }
    final token = await _ensureVkToken();
    if (token == null || !mounted) return;
    setState(() => _busy = true);
    try {
      await chatJoinRoom(
        accessToken: token,
        link: link,
        nickname: nickname,
        password: password,
      );
      _joinPassword.clear();
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    } finally {
      if (mounted) setState(() => _busy = false);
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
    try {
      await chatSendText(text: text);
      _messageInput.clear();
      await _poll();
    } catch (error) {
      _showMessage(_cleanError(error));
    } finally {
      if (mounted) setState(() => _sending = false);
    }
  }

  Future<void> _disconnect() async {
    if (_busy) return;
    final snap = _snapshot;
    final phase = snap?.phase ?? 'idle';
    final failed = phase == 'failed';
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Text(failed ? 'Закрыть комнату?' : 'Отключиться от комнаты?'),
        content: const Text(
          'Все локальные данные комнаты, включая зашифрованную историю '
          'сообщений, будут удалены с этого устройства. Для повторного входа '
          'понадобится пароль комнаты.',
        ),
        actions: [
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
            child: Text(failed ? 'Закрыть и удалить' : 'Отключиться'),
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
      setState(() {
        _savedRooms = list;
        _savedLoading = false;
      });
    } catch (_) {
      if (mounted) setState(() => _savedLoading = false);
    }
  }

  Future<void> _openSavedRoom(_SavedRoom room) async {
    final pass = TextEditingController();
    final password = await showDialog<String>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Пароль комнаты'),
        content: SizedBox(
          width: 380,
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                room.link.isEmpty ? room.roomId : room.link,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(color: VolnaColors.textMuted, fontSize: 12),
              ),
              const SizedBox(height: 14),
              TextField(
                controller: pass,
                autofocus: true,
                obscureText: true,
                onSubmitted: (value) => Navigator.pop(ctx, value),
                decoration: const InputDecoration(
                  labelText: 'Пароль',
                  hintText: 'Введите пароль, заданный при создании комнаты',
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
            onPressed: () => Navigator.pop(ctx, pass.text),
            child: const Text('Открыть'),
          ),
        ],
      ),
    );
    pass.dispose();
    if (password == null || !mounted) return;
    try {
      final raw = await chatOpenHistory(roomId: room.roomId, password: password);
      if (!mounted) return;
      final data = jsonDecode(raw) as Map<String, dynamic>;
      final messages = ((data['messages'] as List<dynamic>?) ?? const <dynamic>[])
          .whereType<Map<String, dynamic>>()
          .map(_ChatMessage.fromJson)
          .toList();
      await showDialog<void>(
        context: context,
        builder: (_) => _SavedHistoryDialog(
          link: data['link'] as String? ?? room.link,
          nickname: data['nickname'] as String? ?? room.nickname,
          role: data['role'] as String? ?? room.role,
          messages: messages,
        ),
      );
    } catch (error) {
      _showMessage(_cleanError(error));
    }
  }

  Future<void> _deleteSavedRoom(_SavedRoom room) async {
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Удалить сохранённую комнату?'),
        content: const Text(
          'Зашифрованная история этой комнаты будет удалена с устройства без '
          'возможности восстановления.',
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
    try {
      await chatDeleteSaved(roomId: room.roomId);
    } catch (error) {
      _showMessage(_cleanError(error));
    }
    await _refreshSavedRooms();
  }

  Future<void> _copyLink(String link) async {
    await Clipboard.setData(ClipboardData(text: link));
    _showMessage('Ссылка скопирована');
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
    return SafeArea(
      child: LayoutBuilder(
        builder: (context, constraints) {
          final compact = constraints.maxWidth < _compactBreakpoint;
          final padding = compact
              ? const EdgeInsets.fromLTRB(12, 10, 12, 10)
              : const EdgeInsets.fromLTRB(22, 16, 22, 18);
          return Padding(
            padding: padding,
            child: _buildBody(snap, compact),
          );
        },
      ),
    );
  }

  Widget _buildBody(_Snapshot? snap, bool compact) {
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
      return compact
          ? SingleChildScrollView(
              padding: const EdgeInsets.symmetric(vertical: 8),
              child: notice,
            )
          : notice;
    }
    if (!_rustReady || snap == null) {
      return const Center(child: CircularProgressIndicator());
    }
    if (snap.phase == 'idle') return _buildLobby(compact);
    return _buildSession(snap, compact);
  }

  // -------------------------------------------------------------------------
  // Лобби
  // -------------------------------------------------------------------------

  Widget _buildLobby(bool compact) {
    if (compact) {
      return SingleChildScrollView(
        padding: const EdgeInsets.only(bottom: 8),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            _brandHeader(),
            const SizedBox(height: 12),
            _vkCard(),
            const SizedBox(height: 12),
            _heroCard(),
            const SizedBox(height: 12),
            _lobbyForm(),
            const SizedBox(height: 12),
            SizedBox(height: 230, child: _savedPanel()),
            const SizedBox(height: 12),
            _howItWorks(),
          ],
        ),
      );
    }
    return Row(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        SizedBox(
          width: 320,
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              _brandHeader(),
              const SizedBox(height: 14),
              _vkCard(),
              const SizedBox(height: 14),
              Expanded(child: _savedPanel()),
            ],
          ),
        ),
        const SizedBox(width: 18),
        Expanded(
          child: SingleChildScrollView(
            padding: const EdgeInsets.only(bottom: 2),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                _heroCard(),
                const SizedBox(height: 16),
                _lobbyForm(),
                const SizedBox(height: 16),
                _howItWorks(),
              ],
            ),
          ),
        ),
      ],
    );
  }

  Widget _brandHeader() {
    return Padding(
      padding: const EdgeInsets.symmetric(horizontal: 4, vertical: 2),
      child: Row(
        children: [
          const VolnaMark(size: 46),
          const SizedBox(width: 12),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                const Text(
                  'Волна',
                  style: TextStyle(
                    fontSize: 25,
                    fontWeight: FontWeight.w800,
                    letterSpacing: 0.2,
                    color: VolnaColors.text,
                    height: 1.1,
                  ),
                ),
                const SizedBox(height: 3),
                Text(
                  'шифрованные комнаты через VK-звонок',
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: TextStyle(
                    fontSize: 11.5,
                    color: VolnaColors.textMuted.withValues(alpha: 0.9),
                    letterSpacing: 0.1,
                  ),
                ),
              ],
            ),
          ),
        ],
      ),
    );
  }

  Widget _vkCard() {
    final color = _vkLoggedIn ? VolnaColors.aqua : VolnaColors.amber;
    return VolnaCard(
      padding: const EdgeInsets.all(14),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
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
                  _vkLoggedIn
                      ? Icons.verified_user_rounded
                      : Icons.person_add_alt_1_rounded,
                  size: 18,
                  color: color,
                ),
              ),
              const SizedBox(width: 10),
              Expanded(
                child: Text(
                  _vkLoggedIn ? 'VK подключён' : 'Нужен вход в VK',
                  style: TextStyle(
                    fontWeight: FontWeight.w800,
                    fontSize: 14,
                    color: color,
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
                  label: const Text('Выйти', style: TextStyle(fontSize: 12.5)),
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
                  child: const Text('Войти'),
                ),
            ],
          ),
          const SizedBox(height: 10),
          Text(
            _vkLoggedIn
                ? 'Звонок идёт с вашего аккаунта VK. Пароль комнаты в VK не передаётся.'
                : 'С декабря 2026 VK не пускает в звонки без аккаунта (ошибка 960). Войдите, чтобы создавать комнаты и подключаться.',
            style: const TextStyle(
              color: VolnaColors.textMuted,
              fontSize: 12,
              height: 1.4,
            ),
          ),
        ],
      ),
    );
  }

  Widget _savedPanel() {
    return VolnaCard(
      padding: const EdgeInsets.fromLTRB(14, 14, 14, 10),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              const Icon(
                Icons.inventory_2_outlined,
                size: 17,
                color: VolnaColors.aqua,
              ),
              const SizedBox(width: 8),
              const Expanded(
                child: Text(
                  'Сохранённые комнаты',
                  style: TextStyle(
                    fontSize: 13.5,
                    fontWeight: FontWeight.w800,
                    color: VolnaColors.text,
                  ),
                ),
              ),
              IconButton(
                tooltip: 'Обновить',
                visualDensity: VisualDensity.compact,
                onPressed: _refreshSavedRooms,
                icon: const Icon(Icons.refresh_rounded, size: 18),
              ),
            ],
          ),
          const SizedBox(height: 4),
          Expanded(
            child: _savedLoading
                ? const Center(child: CircularProgressIndicator())
                : _savedRooms.isEmpty
                    ? Center(
                        child: Padding(
                          padding: const EdgeInsets.all(10),
                          child: Column(
                            mainAxisSize: MainAxisSize.min,
                            children: [
                              Container(
                                width: 46,
                                height: 46,
                                decoration: BoxDecoration(
                                  shape: BoxShape.circle,
                                  color: VolnaColors.surfaceSoft
                                      .withValues(alpha: 0.55),
                                ),
                                child: const Icon(
                                  Icons.lock_clock_outlined,
                                  size: 22,
                                  color: VolnaColors.textFaint,
                                ),
                              ),
                              const SizedBox(height: 12),
                              const Text(
                                'Пока пусто',
                                style: TextStyle(
                                  color: VolnaColors.textMuted,
                                  fontSize: 13.5,
                                  fontWeight: FontWeight.w700,
                                ),
                              ),
                              const SizedBox(height: 6),
                              const Text(
                                'После подключения история комнаты хранится '
                                'здесь в зашифрованном виде — до выхода из '
                                'комнаты или удаления.',
                                textAlign: TextAlign.center,
                                style: TextStyle(
                                  color: VolnaColors.textFaint,
                                  fontSize: 12,
                                  height: 1.45,
                                ),
                              ),
                            ],
                          ),
                        ),
                      )
                    : ListView.separated(
                        padding: const EdgeInsets.only(bottom: 4),
                        itemCount: _savedRooms.length,
                        separatorBuilder: (_, _) => const SizedBox(height: 8),
                        itemBuilder: (_, index) => _savedTile(_savedRooms[index]),
                      ),
          ),
        ],
      ),
    );
  }

  Widget _savedTile(_SavedRoom room) {
    final isOwner = room.role == 'owner';
    final color = isOwner ? VolnaColors.amber : VolnaColors.violet;
    final border = BorderRadius.circular(13);
    return Material(
      color: Colors.transparent,
      borderRadius: border,
      child: Ink(
        decoration: BoxDecoration(
          color: VolnaColors.surfaceHigh.withValues(alpha: 0.62),
          borderRadius: border,
          border: Border.all(color: VolnaColors.strokeSoft),
        ),
        child: InkWell(
          borderRadius: border,
          onTap: () => _openSavedRoom(room),
          child: Padding(
            padding: const EdgeInsets.fromLTRB(10, 9, 2, 9),
            child: Row(
              children: [
                Container(
                  width: 30,
                  height: 30,
                  decoration: BoxDecoration(
                    shape: BoxShape.circle,
                    color: color.withValues(alpha: 0.13),
                  ),
                  child: Icon(
                    isOwner
                        ? Icons.workspace_premium_rounded
                        : Icons.person_rounded,
                    size: 16,
                    color: color,
                  ),
                ),
                const SizedBox(width: 10),
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(
                        room.nickname.isEmpty ? 'Комната' : room.nickname,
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
                        room.link.isEmpty ? room.roomId : room.link,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 11,
                          color: VolnaColors.textMuted,
                        ),
                      ),
                      const SizedBox(height: 2),
                      Text(
                        '${isOwner ? 'владелец' : 'участник'} · '
                        '${room.messages} сообщ. · ${_formatDateTime(room.updatedAtMs)}',
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 10.5,
                          color: VolnaColors.textFaint,
                        ),
                      ),
                    ],
                  ),
                ),
                IconButton(
                  tooltip: 'Удалить',
                  visualDensity: VisualDensity.compact,
                  onPressed: () => _deleteSavedRoom(room),
                  icon: const Icon(
                    Icons.delete_outline_rounded,
                    size: 18,
                    color: VolnaColors.textFaint,
                  ),
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }

  Widget _heroCard() {
    return Container(
      padding: const EdgeInsets.all(22),
      decoration: BoxDecoration(
        borderRadius: BorderRadius.circular(22),
        gradient: const LinearGradient(
          begin: Alignment.topLeft,
          end: Alignment.bottomRight,
          colors: [Color(0xFF12303F), Color(0xFF141C3A)],
        ),
        border: Border.all(color: VolnaColors.stroke.withValues(alpha: 0.7)),
        boxShadow: [
          BoxShadow(
            color: Colors.black.withValues(alpha: 0.22),
            blurRadius: 24,
            offset: const Offset(0, 10),
          ),
        ],
      ),
      child: LayoutBuilder(
        builder: (context, constraints) {
          final text = Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              const Text(
                'Комнаты',
                style: TextStyle(
                  fontSize: 28,
                  fontWeight: FontWeight.w800,
                  letterSpacing: 0.1,
                  color: VolnaColors.text,
                  height: 1.1,
                ),
              ),
              const SizedBox(height: 9),
              const Text(
                'Личные и групповые чаты, которые идут через обычный VK-звонок. '
                'Сообщения шифруются на устройствах участников — VK видит '
                'только зашифрованные пакеты.',
                style: TextStyle(
                  color: VolnaColors.textMuted,
                  fontSize: 13.5,
                  height: 1.5,
                ),
              ),
              const SizedBox(height: 14),
              const Wrap(
                spacing: 8,
                runSpacing: 8,
                children: [
                  VolnaPill(
                    label: 'E2EE AES-256-GCM',
                    color: VolnaColors.aqua,
                    icon: Icons.lock_rounded,
                  ),
                  VolnaPill(
                    label: 'до 20 участников',
                    color: VolnaColors.violet,
                    icon: Icons.groups_rounded,
                  ),
                  VolnaPill(
                    label: 'без VPN',
                    color: VolnaColors.amber,
                    icon: Icons.bolt_rounded,
                  ),
                ],
              ),
            ],
          );
          if (constraints.maxWidth < 560) return text;
          return Row(
            crossAxisAlignment: CrossAxisAlignment.center,
            children: [
              Expanded(child: text),
              const SizedBox(width: 16),
              Container(
                width: 98,
                height: 98,
                decoration: BoxDecoration(
                  shape: BoxShape.circle,
                  color: Colors.white.withValues(alpha: 0.035),
                  border: Border.all(
                    color: Colors.white.withValues(alpha: 0.06),
                  ),
                ),
                alignment: Alignment.center,
                child: const VolnaMark(size: 58),
              ),
            ],
          );
        },
      ),
    );
  }

  Widget _lobbyForm() {
    return VolnaCard(
      padding: const EdgeInsets.all(20),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          _tabSwitcher(),
          const SizedBox(height: 18),
          AnimatedSize(
            duration: const Duration(milliseconds: 180),
            curve: Curves.easeOutCubic,
            alignment: Alignment.topCenter,
            child: Column(
              key: ValueKey<int>(_formTab),
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: _formTab == 0 ? _createFields() : _joinFields(),
            ),
          ),
        ],
      ),
    );
  }

  Widget _tabSwitcher() {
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
            child: _tabItem(
              index: 0,
              icon: Icons.add_comment_rounded,
              label: 'Создать комнату',
            ),
          ),
          Expanded(
            child: _tabItem(
              index: 1,
              icon: Icons.key_rounded,
              label: 'Войти по ссылке',
            ),
          ),
        ],
      ),
    );
  }

  Widget _tabItem({
    required int index,
    required IconData icon,
    required String label,
  }) {
    final selected = _formTab == index;
    final radius = BorderRadius.circular(11);
    return Material(
      color: Colors.transparent,
      borderRadius: radius,
      child: InkWell(
        borderRadius: radius,
        onTap: _busy ? null : () => setState(() => _formTab = index),
        child: AnimatedContainer(
          duration: const Duration(milliseconds: 170),
          padding: const EdgeInsets.symmetric(vertical: 11, horizontal: 8),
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
              const SizedBox(width: 8),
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
            ],
          ),
        ),
      ),
    );
  }

  List<Widget> _createFields() {
    return [
      _field(
        controller: _createNickname,
        label: 'Ваш ник',
        hint: 'Например, Алексей',
        maxLength: 32,
        action: TextInputAction.next,
      ),
      _field(
        controller: _createPassword,
        label: 'Пароль комнаты',
        obscure: true,
        showObscure: _showCreatePassword,
        onToggleObscure: () =>
            setState(() => _showCreatePassword = !_showCreatePassword),
        helper:
            'Не короче 4 символов. По паролю участники входят в комнату и расшифровывается локальная история.',
        action: TextInputAction.next,
      ),
      _field(
        controller: _createLink,
        label: 'Ссылка на VK-звонок (необязательно)',
        hint: 'https://vk.com/call/join/…',
        helper:
            'Можно вставить ссылку на существующий звонок — вход в VK всё равно нужен. Оставьте пустым: новый звонок создастся автоматически, а ссылка появится в комнате.',
        action: TextInputAction.done,
        onSubmitted: (_) => _createRoom(),
      ),
      const SizedBox(height: 2),
      VolnaPrimaryButton(
        label: 'Создать комнату',
        icon: Icons.auto_awesome_rounded,
        loading: _busy,
        onPressed: _busy ? null : _createRoom,
      ),
    ];
  }

  List<Widget> _joinFields() {
    return [
      _field(
        controller: _joinLink,
        label: 'Ссылка на VK-звонок',
        hint: 'https://vk.com/call/join/…',
        helper: 'Ссылка, которую прислал владелец комнаты.',
        action: TextInputAction.next,
      ),
      _field(
        controller: _joinNickname,
        label: 'Ваш ник',
        hint: 'Например, Мария',
        maxLength: 32,
        action: TextInputAction.next,
      ),
      _field(
        controller: _joinPassword,
        label: 'Пароль комнаты',
        obscure: true,
        showObscure: _showJoinPassword,
        onToggleObscure: () =>
            setState(() => _showJoinPassword = !_showJoinPassword),
        helper: 'Без верного пароля подключиться к комнате нельзя.',
        action: TextInputAction.done,
        onSubmitted: (_) => _joinRoom(),
      ),
      const SizedBox(height: 2),
      VolnaPrimaryButton(
        label: 'Подключиться',
        icon: Icons.login_rounded,
        loading: _busy,
        onPressed: _busy ? null : _joinRoom,
      ),
    ];
  }

  Widget _field({
    required TextEditingController controller,
    required String label,
    String? hint,
    String? helper,
    bool obscure = false,
    bool showObscure = false,
    VoidCallback? onToggleObscure,
    int? maxLength,
    TextInputAction? action,
    ValueChanged<String>? onSubmitted,
  }) {
    return Padding(
      padding: const EdgeInsets.only(bottom: 14),
      child: TextField(
        controller: controller,
        obscureText: obscure && !showObscure,
        maxLength: maxLength,
        textInputAction: action,
        onSubmitted: onSubmitted,
        decoration: InputDecoration(
          labelText: label,
          hintText: hint,
          helperText: helper,
          helperMaxLines: 3,
          counterText: '',
          suffixIcon: obscure
              ? IconButton(
                  tooltip: showObscure ? 'Скрыть пароль' : 'Показать пароль',
                  onPressed: onToggleObscure,
                  icon: Icon(
                    showObscure
                        ? Icons.visibility_off_rounded
                        : Icons.visibility_rounded,
                    size: 19,
                    color: VolnaColors.textMuted,
                  ),
                )
              : null,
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
        'Нужен вход в VK: с декабря 2026 VK отключил анонимное подключение к звонкам (ошибка 960).',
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
        '«Отключиться» стирает локальные данные комнаты с устройства — для возврата снова понадобится пароль.',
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
    final isOwner = snap.isOwner;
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
        _roomTopBar(snap, connected: connected, failed: failed, compact: compact),
        if (link != null && link.isNotEmpty && !typingCompact) ...[
          const SizedBox(height: 10),
          _linkBar(link),
        ],
        if (snap.error != null) ...[
          const SizedBox(height: 10),
          _banner(
            icon: Icons.error_outline_rounded,
            color: VolnaColors.coral,
            text: snap.error!,
          ),
        ] else if (snap.status != null) ...[
          const SizedBox(height: 10),
          _banner(
            icon: Icons.info_outline_rounded,
            color: VolnaColors.aqua,
            text: snap.status!,
            spinner: !connected,
          ),
        ],
        const SizedBox(height: 12),
        Expanded(
          child: failed
              ? _buildFailed(snap)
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
                              if (isOwner) ...[
                                Expanded(flex: 4, child: _pendingCard(snap)),
                                const SizedBox(height: 12),
                              ],
                              Expanded(
                                flex: isOwner ? 5 : 1,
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
                      if (snap.isOwner) ...[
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
    final disconnectLabel = connected || failed ? 'Отключиться' : 'Отменить';
    final subtitle = isOwner
        ? 'Вы — владелец и подтверждаете новых участников'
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
                const SizedBox(width: 8),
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
          const SizedBox(width: 10),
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
                'Нажмите «Закрыть комнату», чтобы удалить её локальные данные, '
                'затем попробуйте снова.',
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
                  label: 'Закрыть комнату',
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
    return Container(
      padding: const EdgeInsets.fromLTRB(14, 7, 8, 7),
      decoration: BoxDecoration(
        color: VolnaColors.surfaceHigh.withValues(alpha: 0.55),
        borderRadius: BorderRadius.circular(14),
        border: Border.all(color: VolnaColors.strokeSoft),
      ),
      child: Row(
        children: [
          const Icon(Icons.link_rounded, size: 18, color: VolnaColors.aqua),
          const SizedBox(width: 9),
          Expanded(
            child: SelectableText(
              link,
              maxLines: 1,
              style: const TextStyle(
                color: VolnaColors.textMuted,
                fontSize: 12.5,
              ),
            ),
          ),
          IconButton(
            tooltip: 'Скопировать ссылку',
            visualDensity: VisualDensity.compact,
            onPressed: () => _copyLink(link),
            icon: const Icon(
              Icons.copy_rounded,
              size: 17,
              color: VolnaColors.aqua,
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
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Expanded(
          child: Container(
            decoration: BoxDecoration(
              gradient: LinearGradient(
                begin: Alignment.topCenter,
                end: Alignment.bottomCenter,
                colors: [
                  VolnaColors.surface.withValues(alpha: 0.82),
                  VolnaColors.surface.withValues(alpha: 0.62),
                ],
              ),
              borderRadius: BorderRadius.circular(20),
              border: Border.all(color: VolnaColors.strokeSoft),
            ),
            clipBehavior: Clip.antiAlias,
            child: snap.messages.isEmpty
                ? _emptyMessages(snap.phase)
                : ListView.builder(
                    controller: _scroll,
                    padding: compact
                        ? const EdgeInsets.fromLTRB(10, 12, 10, 6)
                        : const EdgeInsets.fromLTRB(16, 16, 16, 8),
                    itemCount: snap.messages.length,
                    itemBuilder: (_, index) =>
                        _MessageBubble(message: snap.messages[index]),
                  ),
          ),
        ),
        SizedBox(height: compact ? 8 : 12),
        Container(
          padding: const EdgeInsets.all(6),
          decoration: BoxDecoration(
            color: VolnaColors.surfaceHigh.withValues(alpha: 0.78),
            borderRadius: BorderRadius.circular(19),
            border: Border.all(color: VolnaColors.strokeSoft),
          ),
          child: Row(
            crossAxisAlignment: CrossAxisAlignment.end,
            children: [
              Expanded(
                child: TextField(
                  controller: _messageInput,
                  enabled: connected,
                  minLines: 1,
                  maxLines: 4,
                  textInputAction: TextInputAction.send,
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
              const SizedBox(width: 6),
              Tooltip(
                message: 'Отправить',
                child: SizedBox(
                  width: 46,
                  height: 46,
                  child: Material(
                    color: Colors.transparent,
                    borderRadius: BorderRadius.circular(14),
                    child: Ink(
                      decoration: BoxDecoration(
                        borderRadius: BorderRadius.circular(14),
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
                        borderRadius: BorderRadius.circular(14),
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

  Widget _emptyMessages(String phase) {
    final text = switch (phase) {
      'preparing' => 'Подключение к VK-звонку…',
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
    final color = volnaAvatarColor(member.id.isEmpty ? member.nickname : member.id);
    final initial = member.nickname.isEmpty
        ? '?'
        : member.nickname.substring(0, 1).toUpperCase();
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: 4),
      child: Row(
        children: [
          Container(
            width: 28,
            height: 28,
            decoration: BoxDecoration(
              shape: BoxShape.circle,
              color: color.withValues(alpha: 0.16),
              border: Border.all(color: color.withValues(alpha: 0.35)),
            ),
            alignment: Alignment.center,
            child: Text(
              initial,
              style: TextStyle(
                fontSize: 12,
                fontWeight: FontWeight.w800,
                color: color,
              ),
            ),
          ),
          const SizedBox(width: 9),
          Expanded(
            child: Text(
              isMe ? '${member.nickname} · вы' : member.nickname,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                fontSize: 13,
                fontWeight: isMe ? FontWeight.w700 : FontWeight.w500,
                color: VolnaColors.text,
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
// Диалог истории сохранённой комнаты
// ---------------------------------------------------------------------------

class _SavedHistoryDialog extends StatefulWidget {
  const _SavedHistoryDialog({
    required this.link,
    required this.nickname,
    required this.role,
    required this.messages,
  });

  final String link;
  final String nickname;
  final String role;
  final List<_ChatMessage> messages;

  @override
  State<_SavedHistoryDialog> createState() => _SavedHistoryDialogState();
}

class _SavedHistoryDialogState extends State<_SavedHistoryDialog> {
  final ScrollController _scroll = ScrollController();

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted || !_scroll.hasClients) return;
      _scroll.jumpTo(_scroll.position.maxScrollExtent);
    });
  }

  @override
  void dispose() {
    _scroll.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return Dialog(
      insetPadding: const EdgeInsets.symmetric(horizontal: 14, vertical: 24),
      backgroundColor: VolnaColors.surface,
      surfaceTintColor: Colors.transparent,
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.circular(22),
        side: const BorderSide(color: VolnaColors.stroke),
      ),
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 660, maxHeight: 590),
        child: Padding(
          padding: const EdgeInsets.fromLTRB(20, 18, 20, 16),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(
                children: [
                  Container(
                    width: 34,
                    height: 34,
                    decoration: BoxDecoration(
                      shape: BoxShape.circle,
                      color: VolnaColors.aqua.withValues(alpha: 0.12),
                    ),
                    child: const Icon(
                      Icons.lock_rounded,
                      size: 17,
                      color: VolnaColors.aqua,
                    ),
                  ),
                  const SizedBox(width: 10),
                  const Expanded(
                    child: Text(
                      'История комнаты',
                      style: TextStyle(
                        fontSize: 18,
                        fontWeight: FontWeight.w800,
                        color: VolnaColors.text,
                      ),
                    ),
                  ),
                  IconButton(
                    tooltip: 'Закрыть',
                    onPressed: () => Navigator.pop(context),
                    icon: const Icon(Icons.close_rounded, size: 20),
                  ),
                ],
              ),
              const SizedBox(height: 6),
              Text(
                widget.link,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  color: VolnaColors.textMuted,
                  fontSize: 12,
                ),
              ),
              const SizedBox(height: 3),
              Text(
                '${widget.nickname} · '
                '${widget.role == 'owner' ? 'владелец' : 'участник'} · '
                'сообщений: ${widget.messages.length}',
                style: const TextStyle(
                  color: VolnaColors.textFaint,
                  fontSize: 12,
                ),
              ),
              const SizedBox(height: 12),
              const Divider(height: 1, color: VolnaColors.strokeSoft),
              Flexible(
                child: widget.messages.isEmpty
                    ? const Padding(
                        padding: EdgeInsets.symmetric(vertical: 44),
                        child: Center(
                          child: Text(
                            'В истории пока нет сообщений',
                            style: TextStyle(color: VolnaColors.textMuted),
                          ),
                        ),
                      )
                    : ListView.builder(
                        controller: _scroll,
                        padding: const EdgeInsets.only(top: 14),
                        itemCount: widget.messages.length,
                        itemBuilder: (_, index) =>
                            _MessageBubble(message: widget.messages[index]),
                      ),
              ),
            ],
          ),
        ),
      ),
    );
  }
}

// ---------------------------------------------------------------------------
// Пузырь сообщения
// ---------------------------------------------------------------------------

class _MessageBubble extends StatelessWidget {
  const _MessageBubble({required this.message});

  final _ChatMessage message;

  @override
  Widget build(BuildContext context) {
    final mine = message.mine;
    final time = _formatTime(message.sentAtMs);
    final sender = mine
        ? 'Вы'
        : (message.nickname.isEmpty ? 'Участник' : message.nickname);
    final accent = mine
        ? VolnaColors.aquaBright
        : volnaAvatarColor(
            message.senderId.isEmpty ? message.nickname : message.senderId,
          );
    final initial = sender.isEmpty ? '?' : sender.substring(0, 1).toUpperCase();

    final bubble = Container(
      margin: const EdgeInsets.only(bottom: 12),
      padding: const EdgeInsets.fromLTRB(13, 8, 13, 10),
      constraints: const BoxConstraints(maxWidth: 540),
      decoration: BoxDecoration(
        color: mine ? null : VolnaColors.bubbleOther,
        gradient: mine
            ? const LinearGradient(
                begin: Alignment.topLeft,
                end: Alignment.bottomRight,
                colors: [Color(0xFF174652), Color(0xFF103543)],
              )
            : null,
        borderRadius: BorderRadius.only(
          topLeft: const Radius.circular(16),
          topRight: const Radius.circular(16),
          bottomLeft: Radius.circular(mine ? 16 : 5),
          bottomRight: Radius.circular(mine ? 5 : 16),
        ),
        border: Border.all(
          color: mine ? VolnaColors.bubbleMineBorder : VolnaColors.strokeSoft,
        ),
      ),
      child: Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              Flexible(
                child: Text(
                  sender,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: TextStyle(
                    fontSize: 12,
                    fontWeight: FontWeight.w800,
                    color: accent,
                  ),
                ),
              ),
              if (time.isNotEmpty) ...[
                const SizedBox(width: 8),
                Text(
                  time,
                  style: const TextStyle(
                    fontSize: 11,
                    color: VolnaColors.textFaint,
                  ),
                ),
              ],
            ],
          ),
          const SizedBox(height: 3),
          SelectableText(
            message.text,
            style: const TextStyle(
              fontSize: 14,
              height: 1.38,
              color: VolnaColors.text,
            ),
          ),
        ],
      ),
    );

    if (mine) {
      return Align(alignment: Alignment.centerRight, child: bubble);
    }
    return Row(
      crossAxisAlignment: CrossAxisAlignment.end,
      children: [
        Container(
          width: 28,
          height: 28,
          margin: const EdgeInsets.only(right: 8, bottom: 12),
          decoration: BoxDecoration(
            shape: BoxShape.circle,
            color: accent.withValues(alpha: 0.16),
            border: Border.all(color: accent.withValues(alpha: 0.35)),
          ),
          alignment: Alignment.center,
          child: Text(
            initial,
            style: TextStyle(
              fontSize: 11.5,
              fontWeight: FontWeight.w800,
              color: accent,
            ),
          ),
        ),
        Flexible(child: bubble),
      ],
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

String _formatDateTime(int ms) {
  if (ms <= 0) return '';
  final dt = DateTime.fromMillisecondsSinceEpoch(ms);
  return '${_two(dt.day)}.${_two(dt.month)}.${dt.year} '
      '${_two(dt.hour)}:${_two(dt.minute)}';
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

class _Member {
  const _Member({
    required this.id,
    required this.nickname,
    required this.isOwner,
  });

  final String id;
  final String nickname;
  final bool isOwner;

  factory _Member.fromJson(Map<String, dynamic> json) {
    return _Member(
      id: json['id'] as String? ?? '',
      nickname: json['nickname'] as String? ?? '',
      isOwner: json['is_owner'] as bool? ?? false,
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

class _ChatMessage {
  const _ChatMessage({
    required this.senderId,
    required this.nickname,
    required this.text,
    required this.sentAtMs,
    required this.mine,
  });

  final String senderId;
  final String nickname;
  final String text;
  final int sentAtMs;
  final bool mine;

  factory _ChatMessage.fromJson(Map<String, dynamic> json) {
    return _ChatMessage(
      senderId: json['sender_id'] as String? ?? '',
      nickname: json['nickname'] as String? ?? '',
      text: json['text'] as String? ?? '',
      sentAtMs: _asInt(json['sent_at_ms']),
      mine: json['mine'] as bool? ?? false,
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
