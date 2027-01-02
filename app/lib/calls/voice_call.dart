import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:flutter_webrtc/flutter_webrtc.dart';

enum CallPhase { idle, outgoing, incoming, connecting, active }

class CallState {
  const CallState({
    this.phase = CallPhase.idle,
    this.peerId = '',
    this.peerName = '',
    this.muted = false,
    this.speaker = false,
    this.video = false,
    this.cameraOn = true,
    this.connectedAt,
  });

  final CallPhase phase;
  final String peerId;
  final String peerName;
  final bool muted;
  final bool speaker;
  final bool video;
  final bool cameraOn;
  final DateTime? connectedAt;

  bool get inCall => phase != CallPhase.idle;

  CallState copyWith({
    CallPhase? phase,
    String? peerId,
    String? peerName,
    bool? muted,
    bool? speaker,
    bool? video,
    bool? cameraOn,
    DateTime? connectedAt,
  }) {
    return CallState(
      phase: phase ?? this.phase,
      peerId: peerId ?? this.peerId,
      peerName: peerName ?? this.peerName,
      muted: muted ?? this.muted,
      speaker: speaker ?? this.speaker,
      video: video ?? this.video,
      cameraOn: cameraOn ?? this.cameraOn,
      connectedAt: connectedAt ?? this.connectedAt,
    );
  }
}

/// Голосовой 1-на-1 звонок через WebRTC и TURN-серверы VK.
/// Сигналинг (SDP/ICE) идёт через зашифрованный VK-сигналинг комнаты.
class VoiceCallController {
  VoiceCallController({
    required this.onSendSignal,
    required this.onStateChanged,
    this.onEnded,
  });

  final Future<void> Function(String toId, String data) onSendSignal;
  final VoidCallback onStateChanged;
  final void Function(String? message)? onEnded;

  CallState state = const CallState();

  RTCPeerConnection? _pc;
  MediaStream? _localStream;
  final RTCVideoRenderer localRenderer = RTCVideoRenderer();
  final RTCVideoRenderer remoteRenderer = RTCVideoRenderer();
  bool _renderersReady = false;
  String? _incomingOfferSdp;
  final List<RTCIceCandidate> _pendingCandidates = [];
  bool _remoteDescriptionSet = false;
  List<Map<String, dynamic>> _iceServers = [];
  Timer? _timeout;
  Timer? _disconnectTimer;

  bool get inCall => state.inCall;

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
    if ((username ?? '').trim().isNotEmpty) {
      entry['username'] = username!.trim();
    }
    if ((password ?? '').trim().isNotEmpty) {
      entry['credential'] = password!.trim();
    }
    _iceServers = [entry];
  }

  void _setState(CallState next) {
    state = next;
    onStateChanged();
  }

  Future<void> _send(Map<String, dynamic> signal) async {
    if (state.peerId.isEmpty) return;
    try {
      await onSendSignal(state.peerId, jsonEncode(signal));
    } catch (_) {}
  }

  Future<void> startCall(
    String peerId,
    String peerName, {
    bool video = false,
  }) async {
    if (inCall || peerId.isEmpty) return;
    _setState(
      CallState(
        phase: CallPhase.outgoing,
        peerId: peerId,
        peerName: peerName,
        video: video,
      ),
    );
    try {
      await _preparePeer(video: video);
      final offer = await _pc!.createOffer({
        'offerToReceiveAudio': true,
        'offerToReceiveVideo': video,
      });
      await _pc!.setLocalDescription(offer);
      await _send({'type': 'offer', 'sdp': offer.sdp, 'video': video});
      _startTimeout(
        const Duration(seconds: 45),
        'Собеседник не ответил',
      );
    } catch (error) {
      await _finish('Не удалось начать звонок: $error');
    }
  }

  Future<void> handleSignal(String fromId, Map<String, dynamic> signal) async {
    final type = signal['type'] as String? ?? '';
    if (type == 'offer') {
      final sdp = signal['sdp'] as String?;
      if (sdp == null || sdp.isEmpty) return;
      if (inCall) {
        if (state.phase == CallPhase.incoming && state.peerId == fromId) {
          _incomingOfferSdp = sdp;
          return;
        }
        await _send({'type': 'busy'});
        return;
      }
      _incomingOfferSdp = sdp;
      _pendingCandidates.clear();
      _setState(
        CallState(
          phase: CallPhase.incoming,
          peerId: fromId,
          peerName: state.peerName,
          video: signal['video'] == true,
        ),
      );
      _startTimeout(const Duration(seconds: 45), null);
      return;
    }
    if (fromId != state.peerId) return;
    if (type == 'answer') {
      if (_pc == null || _remoteDescriptionSet) return;
      if (state.phase != CallPhase.outgoing &&
          state.phase != CallPhase.connecting) {
        return;
      }
      final sdp = signal['sdp'] as String?;
      if (sdp == null || sdp.isEmpty) return;
      try {
        await _pc!.setRemoteDescription(RTCSessionDescription(sdp, 'answer'));
        _remoteDescriptionSet = true;
        await _flushCandidates();
        _cancelTimeout();
        _setState(state.copyWith(phase: CallPhase.connecting));
        _startTimeout(const Duration(seconds: 35), 'Не удалось соединиться');
      } catch (error) {
        await _finish('Ошибка соединения: $error');
      }
      return;
    }
    if (type == 'candidate') {
      final raw = signal['candidate'] as String?;
      if (raw == null || raw.isEmpty) return;
      final candidate = RTCIceCandidate(
        raw,
        signal['sdpMid'] as String?,
        (signal['sdpMLineIndex'] as num?)?.toInt(),
      );
      if (_pc != null && _remoteDescriptionSet) {
        try {
          await _pc!.addCandidate(candidate);
        } catch (_) {}
      } else if (inCall && state.phase != CallPhase.incoming) {
        _pendingCandidates.add(candidate);
      }
      return;
    }
    if (type == 'decline') {
      await _finish('Звонок отклонён');
      return;
    }
    if (type == 'busy') {
      await _finish('Собеседник сейчас в другом звонке');
      return;
    }
    if (type == 'hangup') {
      await _finish(null);
    }
  }

  Future<void> acceptCall() async {
    if (state.phase != CallPhase.incoming) return;
    final offerSdp = _incomingOfferSdp;
    if (offerSdp == null || offerSdp.isEmpty) {
      await _finish('Некорректный звонок');
      return;
    }
    _cancelTimeout();
    _setState(state.copyWith(phase: CallPhase.connecting));
    try {
      await _preparePeer(video: state.video);
      await _pc!.setRemoteDescription(RTCSessionDescription(offerSdp, 'offer'));
      _remoteDescriptionSet = true;
      await _flushCandidates();
      final answer = await _pc!.createAnswer({
        'offerToReceiveAudio': true,
        'offerToReceiveVideo': state.video,
      });
      await _pc!.setLocalDescription(answer);
      await _send({'type': 'answer', 'sdp': answer.sdp});
      _startTimeout(const Duration(seconds: 35), 'Не удалось соединиться');
    } catch (error) {
      await _finish('Не удалось принять звонок: $error');
    }
  }

  Future<void> declineCall() async {
    if (!inCall) return;
    if (state.phase == CallPhase.incoming) {
      await _send({'type': 'decline'});
    }
    await _finish(null);
  }

  Future<void> hangUp() async {
    if (!inCall) return;
    await _send({'type': 'hangup'});
    await _finish(null);
  }

  Future<void> toggleMute() async {
    if (!inCall) return;
    final muted = !state.muted;
    final tracks = _localStream?.getAudioTracks() ?? const <MediaStreamTrack>[];
    for (final track in tracks) {
      track.enabled = !muted;
    }
    _setState(state.copyWith(muted: muted));
  }

  Future<void> toggleSpeaker() async {
    if (!inCall) return;
    final speaker = !state.speaker;
    try {
      await Helper.setSpeakerphoneOn(speaker);
    } catch (_) {}
    _setState(state.copyWith(speaker: speaker));
  }

  Future<void> toggleCamera() async {
    if (!inCall || !state.video) return;
    final cameraOn = !state.cameraOn;
    for (final track in _localStream?.getVideoTracks() ?? const <MediaStreamTrack>[]) {
      track.enabled = cameraOn;
    }
    _setState(state.copyWith(cameraOn: cameraOn));
  }

  Future<void> forceEnd([String? message]) async {
    if (!inCall && _pc == null) return;
    await _finish(message);
  }

  Future<void> _preparePeer({required bool video}) async {
    final config = <String, dynamic>{
      'iceServers': _iceServers,
      'sdpSemantics': 'unified-plan',
      'bundlePolicy': 'max-bundle',
      'rtcpMuxPolicy': 'require',
    };
    _pc = await createPeerConnection(config, {
      'mandatory': <String, dynamic>{},
      'optional': <dynamic>[],
    });
    _localStream = await navigator.mediaDevices.getUserMedia({
      'audio': true,
      'video': video
          ? {
              'facingMode': 'user',
              'width': {'ideal': 1280},
              'height': {'ideal': 720},
            }
          : false,
    });
    if (video) {
      if (!_renderersReady) {
        await localRenderer.initialize();
        await remoteRenderer.initialize();
        _renderersReady = true;
      }
      localRenderer.srcObject = _localStream;
    }
    _remoteDescriptionSet = false;
    final tracks = _localStream!.getTracks();
    for (final track in tracks) {
      await _pc!.addTrack(track, _localStream!);
    }
    _pc!.onIceCandidate = (candidate) {
      final raw = candidate.candidate;
      if (raw == null || raw.isEmpty) return;
      _send({
        'type': 'candidate',
        'candidate': raw,
        'sdpMid': candidate.sdpMid,
        'sdpMLineIndex': candidate.sdpMLineIndex,
      });
    };
    _pc!.onTrack = (event) {
      // Аудио удалённой стороны воспроизводится нативным аудиодвижком WebRTC.
      if (event.track.kind == 'video' && event.streams.isNotEmpty) {
        remoteRenderer.srcObject = event.streams.first;
      }
    };
    _pc!.onConnectionState = (connectionState) {
      if (connectionState ==
          RTCPeerConnectionState.RTCPeerConnectionStateConnected) {
        _cancelTimeout();
        _disconnectTimer?.cancel();
        try {
          Helper.setSpeakerphoneOn(state.speaker);
        } catch (_) {}
        _setState(state.copyWith(phase: CallPhase.active, connectedAt: DateTime.now()));
      } else if (connectionState ==
          RTCPeerConnectionState.RTCPeerConnectionStateFailed) {
        _finish('Соединение потеряно');
      } else if (connectionState ==
          RTCPeerConnectionState.RTCPeerConnectionStateDisconnected) {
        _disconnectTimer?.cancel();
        _disconnectTimer = Timer(const Duration(seconds: 5), () {
          if (state.phase == CallPhase.active) {
            _finish('Соединение потеряно');
          }
        });
      }
    };
  }

  Future<void> _flushCandidates() async {
    final pending = List<RTCIceCandidate>.from(_pendingCandidates);
    _pendingCandidates.clear();
    for (final candidate in pending) {
      try {
        await _pc?.addCandidate(candidate);
      } catch (_) {}
    }
  }

  void _startTimeout(Duration duration, String? message) {
    _cancelTimeout();
    _timeout = Timer(duration, () {
      if (state.phase != CallPhase.active) {
        _finish(message);
      }
    });
  }

  void _cancelTimeout() {
    _timeout?.cancel();
    _timeout = null;
  }

  Future<void> _finish(String? message) async {
    _cancelTimeout();
    _disconnectTimer?.cancel();
    _disconnectTimer = null;
    final pc = _pc;
    final local = _localStream;
    _pc = null;
    _localStream = null;
    _incomingOfferSdp = null;
    _pendingCandidates.clear();
    _remoteDescriptionSet = false;
    try {
      await pc?.close();
      await pc?.dispose();
    } catch (_) {}
    try {
      for (final track in local?.getTracks() ?? const <MediaStreamTrack>[]) {
        await track.stop();
      }
      await local?.dispose();
    } catch (_) {}
    try {
      await Helper.setSpeakerphoneOn(false);
    } catch (_) {}
    try {
      if (localRenderer.srcObject != null) {
        localRenderer.srcObject = null;
      }
      if (remoteRenderer.srcObject != null) {
        remoteRenderer.srcObject = null;
      }
    } catch (_) {}
    if (state.inCall) {
      _setState(const CallState());
      onEnded?.call(message);
    }
  }
}
