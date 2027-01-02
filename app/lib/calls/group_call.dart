import 'dart:async';
import 'dart:convert';
import 'dart:math';

import 'package:flutter/foundation.dart';
import 'package:flutter_webrtc/flutter_webrtc.dart';

enum GroupCallPhase { idle, incoming, active }

class GroupCallState {
  const GroupCallState({
    this.phase = GroupCallPhase.idle,
    this.callId = '',
    this.hostId = '',
    this.hostName = '',
    this.participants = const <String>{},
    this.muted = false,
    this.speaker = false,
  });

  final GroupCallPhase phase;
  final String callId;
  final String hostId;
  final String hostName;
  final Set<String> participants;
  final bool muted;
  final bool speaker;

  bool get inCall => phase != GroupCallPhase.idle;

  GroupCallState copyWith({
    GroupCallPhase? phase,
    String? callId,
    String? hostId,
    String? hostName,
    Set<String>? participants,
    bool? muted,
    bool? speaker,
  }) {
    return GroupCallState(
      phase: phase ?? this.phase,
      callId: callId ?? this.callId,
      hostId: hostId ?? this.hostId,
      hostName: hostName ?? this.hostName,
      participants: participants ?? this.participants,
      muted: muted ?? this.muted,
      speaker: speaker ?? this.speaker,
    );
  }
}

/// Групповой голосовой звонок: каждый участник соединяется с каждым
/// напрямую через WebRTC (mesh), сигналинг идёт через VK-сигналинг комнаты.
class GroupCallController {
  GroupCallController({
    required this.selfId,
    required this.selfName,
    required this.onSendSignal,
    required this.onStateChanged,
    this.onEnded,
  });

  String selfId;
  String selfName;
  final Future<void> Function(String toId, String data) onSendSignal;
  final VoidCallback onStateChanged;
  final void Function(String? message)? onEnded;

  GroupCallState state = const GroupCallState();
  List<Map<String, dynamic>> _iceServers = [];
  MediaStream? _localStream;
  bool _muted = false;

  final Map<String, RTCPeerConnection> _pcs = <String, RTCPeerConnection>{};
  final Map<String, bool> _remoteSet = <String, bool>{};
  final Map<String, List<RTCIceCandidate>> _pending =
      <String, List<RTCIceCandidate>>{};
  final Set<String> _offering = <String>{};

  bool get inCall => state.inCall;

  void updateSelf(String id, String name) {
    selfId = id;
    selfName = name;
  }

  void configureIce({
    String? username,
    String? password,
    List<String> servers = const [],
  }) {
    final urls = <String>[];
    for (final raw in servers) {
      var value = raw.trim();
      if (value.isEmpty) continue;
      if (value.startsWith('turn://')) {
        value = 'turn:${value.substring(7)}';
      } else if (value.startsWith('turns://')) {
        value = 'turns:${value.substring(8)}';
      }
      urls.add(value);
    }
    if (urls.isEmpty) {
      _iceServers = const [];
      return;
    }
    final entry = <String, dynamic>{'urls': urls};
    if ((username ?? '').trim().isNotEmpty) entry['username'] = username!.trim();
    if ((password ?? '').trim().isNotEmpty) entry['credential'] = password!.trim();
    _iceServers = [entry];
  }

  void _setState(GroupCallState next) {
    state = next;
    onStateChanged();
  }

  Future<void> _send(String toId, Map<String, dynamic> signal) async {
    try {
      await onSendSignal(toId, jsonEncode(signal));
    } catch (_) {}
  }

  String _newCallId() {
    final rng = Random.secure();
    return '${DateTime.now().millisecondsSinceEpoch.toRadixString(36)}-'
        '${List.generate(8, (_) => rng.nextInt(36).toRadixString(36)).join()}';
  }

  Future<void> startCall() async {
    if (inCall || selfId.isEmpty) return;
    final callId = _newCallId();
    _setState(
      GroupCallState(
        phase: GroupCallPhase.active,
        callId: callId,
        hostId: selfId,
        hostName: selfName,
        participants: {selfId},
      ),
    );
    await _send('', {
      'type': 'group_invite',
      'group': true,
      'callId': callId,
      'fromName': selfName,
      'video': false,
    });
    await _send('', {
      'type': 'group_join',
      'group': true,
      'callId': callId,
      'fromName': selfName,
    });
  }

  Future<void> acceptCall() async {
    if (state.phase != GroupCallPhase.incoming) return;
    final callId = state.callId;
    final hostId = state.hostId;
    final participants = <String>{selfId};
    if (hostId.isNotEmpty) participants.add(hostId);
    _setState(state.copyWith(phase: GroupCallPhase.active, participants: participants));
    await _send('', {
      'type': 'group_join',
      'group': true,
      'callId': callId,
      'fromName': selfName,
    });
  }

  Future<void> declineCall() async {
    if (!inCall) return;
    if (state.phase == GroupCallPhase.incoming) {
      if (state.hostId.isNotEmpty) {
        await _send(state.hostId, {
          'type': 'group_decline',
          'group': true,
          'callId': state.callId,
        });
      }
    }
    await _finish(null);
  }

  Future<void> hangUp() async {
    if (!inCall) return;
    if (state.phase == GroupCallPhase.active) {
      await _send('', {
        'type': 'group_leave',
        'group': true,
        'callId': state.callId,
      });
    }
    await _finish(null);
  }

  Future<void> toggleMute() async {
    if (state.phase != GroupCallPhase.active) return;
    _muted = !_muted;
    for (final track in _localStream?.getAudioTracks() ?? const <MediaStreamTrack>[]) {
      track.enabled = !_muted;
    }
    _setState(state.copyWith(muted: _muted));
  }

  Future<void> toggleSpeaker() async {
    if (state.phase != GroupCallPhase.active) return;
    final speaker = !state.speaker;
    try {
      await Helper.setSpeakerphoneOn(speaker);
    } catch (_) {}
    _setState(state.copyWith(speaker: speaker));
  }

  Future<void> forceEnd([String? message]) async {
    if (!inCall && _pcs.isEmpty && _localStream == null) return;
    await _finish(message);
  }

  Future<void> handleSignal(String fromId, Map<String, dynamic> signal) async {
    if (fromId.isEmpty || fromId == selfId) return;
    final to = signal['to'] as String? ?? '';
    if (to.isNotEmpty && to != selfId) return;
    final type = signal['type'] as String? ?? '';
    final callId = signal['callId'] as String? ?? '';
    if (type == 'group_invite') {
      if (state.phase == GroupCallPhase.active) return;
      if (state.phase == GroupCallPhase.incoming) return;
      _setState(
        GroupCallState(
          phase: GroupCallPhase.incoming,
          callId: callId,
          hostId: fromId,
          hostName: signal['fromName'] as String? ?? '',
        ),
      );
      return;
    }
    if (type == 'group_decline') {
      if (state.phase == GroupCallPhase.incoming && fromId == state.hostId) {
        await _finish('Групповой звонок отклонён');
      }
      return;
    }
    if (state.phase != GroupCallPhase.active || state.callId != callId) return;
    if (type == 'group_join') {
      final participants = {...state.participants, fromId};
      _setState(state.copyWith(participants: participants));
      if (selfId.compareTo(fromId) < 0) {
        await _makeOffer(fromId);
      } else {
        await _send(fromId, {
          'type': 'group_hello',
          'group': true,
          'callId': callId,
          'fromName': selfName,
        });
      }
      return;
    }
    if (type == 'group_hello') {
      final participants = {...state.participants, fromId};
      _setState(state.copyWith(participants: participants));
      if (selfId.compareTo(fromId) < 0) {
        await _makeOffer(fromId);
      }
      return;
    }
    if (type == 'group_leave') {
      await _removePeer(fromId);
      final participants = {...state.participants}..remove(fromId);
      _setState(state.copyWith(participants: participants));
      if (participants.length <= 1 && fromId == state.hostId) {
        // Хост вышел и других собеседников не осталось — завершаем.
        if (participants.length <= 1) {
          await _finish(null);
        }
      }
      return;
    }
    if (type == 'offer') {
      await _handleOffer(fromId, signal['sdp'] as String? ?? '', callId);
      return;
    }
    if (type == 'answer') {
      await _handleAnswer(fromId, signal['sdp'] as String? ?? '');
      return;
    }
    if (type == 'candidate') {
      await _handleCandidate(fromId, signal);
    }
  }

  Future<void> _ensureLocal() async {
    if (_localStream != null) return;
    _localStream = await navigator.mediaDevices.getUserMedia({
      'audio': true,
      'video': false,
    });
    for (final track in _localStream!.getAudioTracks()) {
      track.enabled = !_muted;
    }
  }

  Future<RTCPeerConnection> _ensurePc(String peerId) async {
    final existing = _pcs[peerId];
    if (existing != null) return existing;
    await _ensureLocal();
    final config = <String, dynamic>{
      'iceServers': _iceServers,
      'sdpSemantics': 'unified-plan',
      'bundlePolicy': 'max-bundle',
      'rtcpMuxPolicy': 'require',
    };
    final pc = await createPeerConnection(config, {
      'mandatory': <String, dynamic>{},
      'optional': <dynamic>[],
    });
    _pcs[peerId] = pc;
    _remoteSet[peerId] = false;
    for (final track in _localStream!.getTracks()) {
      await pc.addTrack(track, _localStream!);
    }
    pc.onIceCandidate = (candidate) {
      final raw = candidate.candidate;
      if (raw == null || raw.isEmpty) return;
      _send(peerId, {
        'type': 'candidate',
        'group': true,
        'callId': state.callId,
        'to': peerId,
        'candidate': raw,
        'sdpMid': candidate.sdpMid,
        'sdpMLineIndex': candidate.sdpMLineIndex,
      });
    };
    pc.onConnectionState = (connectionState) {
      if (connectionState ==
          RTCPeerConnectionState.RTCPeerConnectionStateConnected) {
        final participants = {...state.participants, peerId};
        _setState(state.copyWith(participants: participants));
      } else if (connectionState ==
          RTCPeerConnectionState.RTCPeerConnectionStateFailed) {
        unawaited(_removePeer(peerId));
      }
    };
    return pc;
  }

  Future<void> _makeOffer(String peerId) async {
    if (!_offering.add(peerId)) return;
    try {
      final pc = await _ensurePc(peerId);
      final offer = await pc.createOffer({
        'offerToReceiveAudio': true,
        'offerToReceiveVideo': false,
      });
      await pc.setLocalDescription(offer);
      await _send(peerId, {
        'type': 'offer',
        'group': true,
        'callId': state.callId,
        'to': peerId,
        'sdp': offer.sdp,
      });
    } catch (_) {
    } finally {
      _offering.remove(peerId);
    }
  }

  Future<void> _handleOffer(String fromId, String sdp, String callId) async {
    if (sdp.isEmpty) return;
    final pc = await _ensurePc(fromId);
    if (_remoteSet[fromId] == true) return;
    try {
      await pc.setRemoteDescription(RTCSessionDescription(sdp, 'offer'));
      _remoteSet[fromId] = true;
      await _flushCandidates(fromId);
      final answer = await pc.createAnswer({
        'offerToReceiveAudio': true,
        'offerToReceiveVideo': false,
      });
      await pc.setLocalDescription(answer);
      await _send(fromId, {
        'type': 'answer',
        'group': true,
        'callId': callId,
        'to': fromId,
        'sdp': answer.sdp,
      });
    } catch (_) {}
  }

  Future<void> _handleAnswer(String fromId, String sdp) async {
    if (sdp.isEmpty) return;
    final pc = _pcs[fromId];
    if (pc == null || _remoteSet[fromId] == true) return;
    try {
      await pc.setRemoteDescription(RTCSessionDescription(sdp, 'answer'));
      _remoteSet[fromId] = true;
      await _flushCandidates(fromId);
    } catch (_) {}
  }

  Future<void> _handleCandidate(
    String fromId,
    Map<String, dynamic> signal,
  ) async {
    final raw = signal['candidate'] as String?;
    if (raw == null || raw.isEmpty) return;
    final candidate = RTCIceCandidate(
      raw,
      signal['sdpMid'] as String?,
      (signal['sdpMLineIndex'] as num?)?.toInt(),
    );
    final pc = _pcs[fromId];
    if (pc != null && _remoteSet[fromId] == true) {
      try {
        await pc.addCandidate(candidate);
      } catch (_) {}
    } else {
      _pending.putIfAbsent(fromId, () => []).add(candidate);
    }
  }

  Future<void> _flushCandidates(String peerId) async {
    final pc = _pcs[peerId];
    final list = _pending.remove(peerId);
    if (pc == null || list == null) return;
    for (final candidate in list) {
      try {
        await pc.addCandidate(candidate);
      } catch (_) {}
    }
  }

  Future<void> _removePeer(String peerId) async {
    _offering.remove(peerId);
    _remoteSet.remove(peerId);
    _pending.remove(peerId);
    final pc = _pcs.remove(peerId);
    if (pc != null) {
      try {
        await pc.close();
        await pc.dispose();
      } catch (_) {}
    }
  }

  Future<void> _finish(String? message) async {
    final wasInCall = state.inCall;
    for (final peerId in _pcs.keys.toList()) {
      await _removePeer(peerId);
    }
    _offering.clear();
    _pending.clear();
    final local = _localStream;
    _localStream = null;
    if (local != null) {
      try {
        for (final track in local.getTracks()) {
          await track.stop();
        }
        await local.dispose();
      } catch (_) {}
    }
    try {
      await Helper.setSpeakerphoneOn(false);
    } catch (_) {}
    if (wasInCall) {
      _setState(const GroupCallState());
      onEnded?.call(message);
    }
  }
}
