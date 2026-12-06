import 'dart:async';
import 'dart:convert';
import 'dart:typed_data';

import 'context.dart';

class DenialKimpanelState {
  const DenialKimpanelState({
    this.visible = false,
    this.preedit = '',
    this.aux = '',
    this.candidates = const <String>[],
    this.labels = const <String>[],
    this.cursor = -1,
    this.hasPrev = false,
    this.hasNext = false,
  });

  factory DenialKimpanelState.fromJson(Map<String, dynamic> json) {
    final rawCandidates = json['candidates'];
    final rawLabels = json['labels'];
    return DenialKimpanelState(
      visible: json['visible'] == true,
      preedit: json['preedit'] is String ? json['preedit'] as String : '',
      aux: json['aux'] is String ? json['aux'] as String : '',
      candidates: rawCandidates is List
          ? List<String>.unmodifiable(rawCandidates.whereType<String>())
          : const <String>[],
      labels: rawLabels is List
          ? List<String>.unmodifiable(rawLabels.whereType<String>())
          : const <String>[],
      cursor: json['cursor'] is int ? json['cursor'] as int : -1,
      hasPrev: json['has_prev'] == true,
      hasNext: json['has_next'] == true,
    );
  }

  final bool visible;
  final String preedit;
  final String aux;
  final List<String> candidates;
  final List<String> labels;
  final int cursor;
  final bool hasPrev;
  final bool hasNext;

  bool get hasContent =>
      visible &&
      (candidates.isNotEmpty || preedit.isNotEmpty || aux.isNotEmpty);

  String get composingText => preedit.isNotEmpty ? preedit : aux;
}

final class BridgeKimpanelClient {
  BridgeKimpanelClient(this._context);

  static const String controlChannel = 'denial/kimpanel';
  static const String stateChannel = 'denial/kimpanel_state';

  final BridgeContext _context;
  final _states = StreamController<DenialKimpanelState>.broadcast(sync: true);
  DenialKimpanelState _latest = const DenialKimpanelState();

  Stream<DenialKimpanelState> get states => _states.stream;
  DenialKimpanelState get latest => _latest;

  void _send(Map<String, Object?> command) {
    _context.platform
        .send(
          controlChannel,
          ByteData.sublistView(
            Uint8List.fromList(utf8.encode(jsonEncode(command))),
          ),
        )
        ?.catchError((Object _) => null);
  }

  void read() => _send(<String, Object?>{'kind': 'read'});

  void setActive(bool active) =>
      _send(<String, Object?>{'kind': 'set_active', 'active': active});

  void selectCandidate(int index) =>
      _send(<String, Object?>{'kind': 'select', 'index': index});

  void pageUp() => _send(<String, Object?>{'kind': 'page_up'});

  void pageDown() => _send(<String, Object?>{'kind': 'page_down'});

  Future<ByteData?> handleState(ByteData? packet) async {
    if (packet == null || _states.isClosed) return null;
    try {
      final decoded = jsonDecode(
        utf8.decode(
          packet.buffer.asUint8List(packet.offsetInBytes, packet.lengthInBytes),
        ),
      );
      if (decoded is Map<String, dynamic>) {
        final next = DenialKimpanelState.fromJson(decoded);
        _latest = next;
        _states.add(next);
      }
    } on Object {
      // Ignore malformed state packets from native.
    }
    return null;
  }

  void dispose() => unawaited(_states.close());
}
