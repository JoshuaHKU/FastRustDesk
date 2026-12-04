// FastRustDesk 1.6.0 UI: second screen, remote wake, access records, alerts and
// blacklist (FastRustDesk-DESIGN-v1.6.md, sections 3, 5 and 7).
//
// Server calls go through `mainGetCommon('fast-user-api:<json>')`
// (src/hbbs_http/fast_api.rs::user_api), so no bridge function had to be added.

import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:get/get.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/fast/fast_api.dart';
import 'package:flutter_hbb/common/widgets/peer_card.dart';
import 'package:flutter_hbb/desktop/widgets/popup_menu.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/peer_model.dart';
import 'package:flutter_hbb/models/peer_tab_model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/models/state_model.dart';

/// `{"status":n,"body":...}` or `{"error":"..."}`.
Future<Map<String, dynamic>> fastUserApi(String method, String path,
    [Map<String, dynamic>? body]) async {
  try {
    final raw = await bind.mainGetCommon(
        key: 'fast-user-api:${jsonEncode({
          'method': method,
          'path': path,
          'body': body ?? {}
        })}');
    final v = jsonDecode(raw);
    if (v is Map<String, dynamic>) return v;
  } catch (e) {
    return {'error': e.toString()};
  }
  return {'error': 'bad response'};
}

/// The body when the call worked and the server reported no error, else null
/// (and a toast with the translated reason; the raw detail is only logged).
Future<dynamic> _call(String method, String path,
    [Map<String, dynamic>? body]) async {
  final r = parseFastAnswer(await fastUserApi(method, path, body));
  if (!r.ok) {
    logFastError('$method $path', r);
    showToast(translate(r.errorKey));
    return null;
  }
  return r.data;
}

/// D17: asks before an action that affects another device.
Future<bool> _confirm(String titleKey, String text) async {
  final r = await gFFI.dialogManager.show<bool>((setState, close, ctx) {
    return CustomAlertDialog(
      title: Text(translate(titleKey)),
      content: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 420),
          child: Text(text)),
      actions: [
        dialogButton('Cancel', onPressed: () => close(false), isOutline: true),
        dialogButton('OK', onPressed: () => close(true)),
      ],
      onCancel: () => close(false),
      onSubmit: () => close(true),
    );
  });
  return r == true;
}

/// D17: features that need a desktop device (wake proxies, the audit API's
/// dialogs, pushing updates). Mobile and web hide them.
enum FastFeature { wake, accessRecords, updateDevice, secondScreen }

bool fastFeatureAvailable(FastFeature f) {
  switch (f) {
    case FastFeature.wake:
    case FastFeature.accessRecords:
    case FastFeature.updateDevice:
    case FastFeature.secondScreen:
      return isDesktop;
  }
}

/// UTC "2026-11-29T14:12:12Z" -> local "11-29 22:12:12".
String _localTime(dynamic s) {
  if (s is! String || s.isEmpty) return '';
  final t = DateTime.tryParse(s);
  if (t == null) return s;
  final l = t.toLocal();
  String two(int n) => n.toString().padLeft(2, '0');
  return '${two(l.month)}-${two(l.day)} ${two(l.hour)}:${two(l.minute)}:${two(l.second)}';
}

String _duration(dynamic start, dynamic end) {
  final a = DateTime.tryParse(start ?? '');
  final b = end == null ? DateTime.now() : DateTime.tryParse(end);
  if (a == null || b == null) return '';
  final m = b.difference(a).inMinutes;
  if (m < 1) return translate('fast_dur_lt1');
  if (m < 60) return translate('fast_dur_min').replaceAll('{m}', '$m');
  return translate('fast_dur_hm')
      .replaceAll('{h}', '${m ~/ 60}')
      .replaceAll('{m}', '${m % 60}');
}

// ---------------------------------------------------------------- second screen

/// Peer card entry "Connect as second screen...". Writes a one-shot, time-stamped
/// peer option (client.rs::fast_second_screen_request) and connects normally.
void showSecondScreenDialog(
    BuildContext context, Peer peer, PeerTabIndex tab) async {
  final last = await bind.mainGetPeerOption(
      id: peer.id, key: 'fast-second-screen-placement');
  var placement = int.tryParse(last) ?? 0;
  var allowInput = false;
  gFFI.dialogManager.show((setState, close, ctx) {
    submit() async {
      await bind.mainSetPeerOption(
          id: peer.id,
          key: 'fast-second-screen-placement',
          value: '$placement');
      final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      await bind.mainSetPeerOption(
          id: peer.id,
          key: 'fast-second-screen',
          value: '$placement|$now|${allowInput ? 1 : 0}');
      close();
      // ignore: use_build_context_synchronously
      connectInPeerTab(context, peer, tab);
    }

    Widget opt(int v, String label) => RadioListTile<int>(
          dense: true,
          contentPadding: EdgeInsets.zero,
          value: v,
          groupValue: placement,
          onChanged: (x) => setState(() => placement = x ?? 0),
          title: Text(translate(label)),
        );
    return CustomAlertDialog(
      title: Text(translate('fast_second_screen')),
      content: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 420),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Text(translate('fast_second_screen_tip')),
            const SizedBox(height: 8),
            Text(translate('fast_second_screen_where'),
                style: const TextStyle(fontWeight: FontWeight.bold)),
            opt(0, 'fast_place_right'),
            opt(1, 'fast_place_left'),
            opt(2, 'fast_place_above'),
            opt(3, 'fast_place_below'),
            CheckboxListTile(
              dense: true,
              contentPadding: EdgeInsets.zero,
              value: allowInput,
              onChanged: (v) => setState(() => allowInput = v ?? false),
              title: Text(translate('fast_second_screen_input')),
            ),
          ],
        ),
      ),
      actions: [
        dialogButton('Cancel', onPressed: close, isOutline: true),
        dialogButton('Connect', onPressed: submit),
      ],
      onCancel: close,
      onSubmit: submit,
    );
  });
}

/// Called once per session after the peer info arrives. If this connection was
/// started as a second screen: full screen, and input blocked in this window
/// only unless the user asked for input. Nothing is persisted, so there is
/// nothing to restore; fastSecondScreenEnd only clears the one-shot request.
Future<void> fastSecondScreenBegin(FFI ffi, PeerInfo pi) async {
  final id = ffi.id;
  final v = await bind.mainGetPeerOption(id: id, key: 'fast-second-screen');
  final parts = v.split('|');
  if (parts.length < 2) return;
  final ts = int.tryParse(parts[1]) ?? 0;
  final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
  if ((now - ts).abs() > 60) return;
  if (!pi.fastSecondScreen) {
    showToast(translate('fast_second_screen_unsupported'));
    return;
  }
  ffi.ffiModel.fastSecondScreen = true;
  final allowInput = parts.length > 2 && parts[2] == '1';
  // "View only" for this session only: block input in this window, nothing else.
  // Not the view-only toggle: that is a persisted peer option, and it also asks
  // the controlled side to disable keyboard and mouse for the connection. A
  // session that ended without restoring it left every later connection to the
  // Mac unable to type or click (seen on a Windows controller, 2026-11-30).
  ffi.ffiModel.fastSecondScreenNoInput = !allowInput;
  if (!allowInput) ffi.ffiModel.setViewOnly(id, true);
  // Keep the request fresh while the session lives, so an automatic reconnect
  // asks for a second screen again; fastSecondScreenEnd clears it. A crashed
  // app leaves a value that expires after 60 s (client.rs).
  ffi.ffiModel.fastSecondScreenTimer?.cancel();
  ffi.ffiModel.fastSecondScreenTimer =
      Timer.periodic(const Duration(seconds: 30), (_) {
    final t = DateTime.now().millisecondsSinceEpoch ~/ 1000;
    bind.mainSetPeerOption(
        id: id,
        key: 'fast-second-screen',
        value: '${parts[0]}|$t|${allowInput ? 1 : 0}');
  });
  if (isDesktop) stateGlobal.setFullscreen(true);
}

void fastSecondScreenEnd(FFI ffi) {
  if (!ffi.ffiModel.fastSecondScreen) return;
  ffi.ffiModel.fastSecondScreen = false;
  ffi.ffiModel.fastSecondScreenTimer?.cancel();
  ffi.ffiModel.fastSecondScreenTimer = null;
  bind.mainSetPeerOption(id: ffi.id, key: 'fast-second-screen', value: '');
  ffi.ffiModel.fastSecondScreenNoInput = false;
}

// ---------------------------------------------------------------- remote wake

void showRemoteWakeDialog(String id, String name) async {
  // A machine on our own LAN can still be woken the upstream way, signed in or not.
  bind.mainWol(id: id);
  final start = await _call('POST', '/api/fast/wake', {'id': id});
  if (start == null) return;
  final task = start['task'] as String? ?? '';
  final proxies = ((start['proxies'] as List?) ?? [])
      .map((p) =>
          (p['name'] as String?)?.isNotEmpty == true ? p['name'] : p['id'])
      .join(', ');
  var status = 'queued';
  var by = proxies;
  Timer? timer;
  // D17: the poll timer must stop however the dialog is closed.
  await gFFI.dialogManager.show((setState, close, ctx) {
    timer ??= Timer.periodic(const Duration(seconds: 3), (t) async {
      final r = parseFastAnswer(await fastUserApi('GET', '/api/fast/wake/$task'));
      final b = r.data;
      if (b is Map && b['status'] is String) {
        setState(() {
          status = b['status'];
          final d = b['detail'];
          if (d is Map && d['by'] != null) by = d['by'].toString();
        });
        if (['online', 'timeout', 'failed'].contains(status)) t.cancel();
      }
    });
    Widget step(String key, bool done, bool active) => ListTile(
          dense: true,
          leading: done
              ? const Icon(Icons.check_circle, color: Colors.green)
              : (active
                  ? const SizedBox(
                      width: 20,
                      height: 20,
                      child: CircularProgressIndicator(strokeWidth: 2))
                  : const Icon(Icons.radio_button_unchecked)),
          title: Text(translate(key).replaceAll('{by}', by)),
        );
    final sent = ['sent', 'online'].contains(status);
    return CustomAlertDialog(
      title: Text('${translate('fast_wake')} $name'),
      content: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 420),
        child: Column(mainAxisSize: MainAxisSize.min, children: [
          step('fast_wake_queued', true, false),
          step('fast_wake_sent', sent, status == 'queued'),
          step('fast_wake_online', status == 'online', status == 'sent'),
          if (status == 'timeout' || status == 'failed')
            Text(translate('fast_wake_$status'),
                style: const TextStyle(color: Colors.red)),
        ]),
      ),
      actions: [
        dialogButton('Close', onPressed: () {
          timer?.cancel();
          close();
        }),
      ],
      onCancel: () {
        timer?.cancel();
        close();
      },
    );
  });
  timer?.cancel();
}

// ---------------------------------------------------------------- access records

void showAccessRecordsDialog({String? deviceId}) async {
  var kind = 'conn';
  var device = deviceId ?? '';
  List<dynamic> items = [];
  dynamic next;
  var loading = false;
  var inited = false;
  // D17: one controller for the dialog's life (it was recreated on every
  // rebuild, losing the cursor and half-typed text).
  final deviceCtl = TextEditingController(text: device);

  Future<void> load(StateSetter setState, {bool more = false}) async {
    if (loading) return;
    setState(() => loading = true);
    var path = '/api/fast/audit?kind=$kind&limit=50';
    if (device.isNotEmpty)
      path += '&device=${Uri.encodeQueryComponent(device)}';
    if (more && next != null) path += '&before=$next';
    final b = await _call('GET', path);
    setState(() {
      loading = false;
      if (b is Map) {
        final got = (b['items'] as List?) ?? [];
        items = more ? [...items, ...got] : got;
        next = b['next'];
      }
    });
  }

  gFFI.dialogManager.show((setState, close, ctx) {
    if (!inited) {
      inited = true;
      Future.microtask(() => load(setState));
    }
    Widget row(dynamic x) {
      if (kind == 'conn') {
        final who = '${x['peer_name'] ?? ''} ${x['peer_id'] ?? ''}'.trim();
        final authed = x['auth_at'] != null;
        return ListTile(
          dense: true,
          title: Text(
              '${_localTime(x['start'] ?? x['auth_at'])}  ${x['device_name'] ?? x['device']}  ←  ${who.isEmpty ? translate('fast_unauthenticated') : who}'),
          subtitle: Text([
            x['ip'] ?? '',
            if (authed) x['auth'] ?? '',
            if (authed) _duration(x['start'] ?? x['auth_at'], x['end']),
            if (!authed) translate('fast_attempt_only'),
          ].where((s) => s.toString().isNotEmpty).join(' · ')),
          trailing: x['live'] == true
              ? dialogButton('fast_disconnect', onPressed: () async {
                  if (!await _confirm('fast_disconnect',
                      translate('fast_disconnect_confirm').replaceAll('{who}', who))) {
                    return;
                  }
                  final r = await _call('POST', '/api/fast/disconnect',
                      {'id': x['device'], 'conn_id': x['conn_id']});
                  if (r != null) showToast(translate('fast_disconnect_sent'));
                })
              : null,
        );
      }
      if (kind == 'alarm') {
        final info = x['info'];
        return ListTile(
          dense: true,
          leading: const Icon(Icons.warning_amber, color: Colors.orange),
          title: Text(
              '${_localTime(x['at'])}  ${x['device_name'] ?? x['device']}  ${x['name'] ?? ''}'),
          subtitle: Text(info is Map
              ? (info['ip'] ?? info['id'] ?? '').toString()
              : '$info'),
        );
      }
      final info = x['info'];
      return ListTile(
        dense: true,
        title: Text(
            '${_localTime(x['at'])}  ${x['device_name'] ?? x['device']}  ${x['typ'] == 0 ? '→' : '←'}  ${x['peer_id'] ?? ''}'),
        subtitle: Text(
            '${x['path'] ?? ''}  ${info is Map ? '${info['num'] ?? ''} ${translate('fast_files')}' : ''}'),
      );
    }

    return CustomAlertDialog(
      title: Row(children: [
        Expanded(child: Text(translate('fast_access_records'))),
        IconButton(
            tooltip: translate('fast_notify_settings'),
            icon: const Icon(Icons.notifications_active_outlined),
            onPressed: showNotifySettingsDialog),
        IconButton(
            tooltip: translate('fast_blacklist'),
            icon: const Icon(Icons.block),
            onPressed: showBlacklistDialog),
        IconButton(
            tooltip: translate('fast_refresh'),
            icon: const Icon(Icons.refresh),
            onPressed: () => load(setState)),
      ]),
      content: SizedBox(
        width: 680,
        height: 460,
        child: Column(children: [
          Row(children: [
            for (final k in ['conn', 'file', 'alarm'])
              Padding(
                padding: const EdgeInsets.only(right: 8),
                child: ChoiceChip(
                  label: Text(translate('fast_records_$k')),
                  selected: kind == k,
                  onSelected: (_) {
                    setState(() => kind = k);
                    load(setState);
                  },
                ),
              ),
            const Spacer(),
            SizedBox(
              width: 180,
              child: TextField(
                controller: deviceCtl,
                decoration: InputDecoration(
                    isDense: true, hintText: translate('fast_filter_device')),
                onSubmitted: (v) {
                  device = v.trim();
                  load(setState);
                },
              ),
            ),
          ]),
          const Divider(),
          Expanded(
            child: items.isEmpty
                ? Center(
                    child: loading
                        ? const CircularProgressIndicator()
                        : Text(translate('fast_no_records')))
                : ListView.builder(
                    itemCount: items.length + (next != null ? 1 : 0),
                    itemBuilder: (c, i) => i < items.length
                        ? row(items[i])
                        : TextButton(
                            onPressed: () => load(setState, more: true),
                            child: Text(translate('fast_load_more'))),
                  ),
          ),
        ]),
      ),
      actions: [dialogButton('Close', onPressed: close)],
      onCancel: close,
    );
  });
}

// ---------------------------------------------------------------- notifications

void showNotifySettingsDialog() async {
  final cfg = await _call('GET', '/api/fast/notify');
  if (cfg is! Map) return;
  final channels = <Map<String, dynamic>>[
    for (final c in (cfg['channels'] as List? ?? []))
      {'kind': c['kind'], 'url': TextEditingController(text: c['url'])}
  ];
  final flags = <String, bool>{
    for (final k in [
      'on_auth',
      'on_alarm',
      'on_close',
      'on_file',
      'skip_same_account'
    ])
      k: cfg[k] == true
  };
  Map<String, dynamic> payload() => {
        'channels': [
          for (final c in channels)
            if ((c['url'] as TextEditingController).text.trim().isNotEmpty)
              {
                'kind': c['kind'],
                'url': (c['url'] as TextEditingController).text.trim()
              }
        ],
        ...flags,
      };
  gFFI.dialogManager.show((setState, close, ctx) {
    return CustomAlertDialog(
      title: Text(translate('fast_notify_settings')),
      content: SizedBox(
        width: 560,
        child: SingleChildScrollView(
          child: Column(mainAxisSize: MainAxisSize.min, children: [
            for (final c in channels)
              Row(children: [
                DropdownButton<String>(
                  value: c['kind'],
                  items: [
                    for (final k in ['wecom', 'bark', 'webhook'])
                      DropdownMenuItem(
                          value: k, child: Text(translate('fast_ch_$k')))
                  ],
                  onChanged: (v) => setState(() => c['kind'] = v),
                ),
                const SizedBox(width: 8),
                Expanded(
                    child: TextField(
                        controller: c['url'],
                        decoration: const InputDecoration(
                            isDense: true, hintText: 'https://...'))),
                IconButton(
                    icon: const Icon(Icons.delete_outline),
                    onPressed: () => setState(() => channels.remove(c))),
              ]),
            Align(
              alignment: Alignment.centerLeft,
              child: TextButton.icon(
                icon: const Icon(Icons.add),
                label: Text(translate('fast_add_channel')),
                onPressed: () => setState(() => channels
                    .add({'kind': 'wecom', 'url': TextEditingController()})),
              ),
            ),
            const Divider(),
            for (final k in flags.keys)
              CheckboxListTile(
                dense: true,
                contentPadding: EdgeInsets.zero,
                value: flags[k],
                onChanged: (v) => setState(() => flags[k] = v ?? false),
                title: Text(translate('fast_notify_$k')),
              ),
          ]),
        ),
      ),
      actions: [
        dialogButton('fast_send_test', isOutline: true, onPressed: () async {
          if (await _call('POST', '/api/fast/notify', payload()) == null)
            return;
          final r = await _call('POST', '/api/fast/notify/test');
          if (r is Map) {
            final res = (r['results'] as List? ?? []);
            showToast(res.isEmpty
                ? translate('fast_no_channel')
                : res
                    .map((x) =>
                        '${translate('fast_ch_${x['kind']}')}: ${x['ok'] == true ? 'OK' : '✗'}')
                    .join('  '));
          }
        }),
        dialogButton('Cancel', onPressed: close, isOutline: true),
        dialogButton('Save', onPressed: () async {
          if (await _call('POST', '/api/fast/notify', payload()) != null)
            close();
        }),
      ],
      onCancel: close,
    );
  });
}

// ---------------------------------------------------------------- blacklist

void showBlacklistDialog() async {
  final bl = await _call('GET', '/api/fast/blacklist');
  if (bl is! Map) return;
  final ids =
      TextEditingController(text: ((bl['ids'] as List?) ?? []).join('\n'));
  final ips =
      TextEditingController(text: ((bl['ips'] as List?) ?? []).join('\n'));
  List<String> lines(TextEditingController c) => c.text
      .split(RegExp(r'[\s,]+'))
      .map((s) => s.trim())
      .where((s) => s.isNotEmpty)
      .toList();
  gFFI.dialogManager.show((setState, close, ctx) {
    return CustomAlertDialog(
      title: Text(translate('fast_blacklist')),
      content: SizedBox(
        width: 520,
        child: Column(mainAxisSize: MainAxisSize.min, children: [
          Text(translate('fast_blacklist_tip'),
              style: const TextStyle(fontSize: 12)),
          const SizedBox(height: 8),
          TextField(
            controller: ips,
            minLines: 3,
            maxLines: 6,
            decoration: InputDecoration(
                labelText: translate('fast_blacklist_ips'),
                hintText: '203.0.113.9\n198.51.100.0/24'),
          ),
          TextField(
            controller: ids,
            minLines: 2,
            maxLines: 4,
            decoration:
                InputDecoration(labelText: translate('fast_blacklist_ids')),
          ),
        ]),
      ),
      actions: [
        dialogButton('Cancel', onPressed: close, isOutline: true),
        dialogButton('Save', onPressed: () async {
          final raw = await fastUserApi('POST', '/api/fast/blacklist',
              {'ids': lines(ids), 'ips': lines(ips)});
          final r = parseFastAnswer(raw);
          // D17: any error in the answer is a failed save, not only bad_ip.
          if (!r.ok) {
            logFastError('save blacklist', r);
            final b = raw['body'];
            final items = (b is Map && b['items'] is List) ? (b['items'] as List) : const [];
            showToast(items.isEmpty
                ? translate(r.errorKey)
                : '${translate(r.errorKey)}: ${items.join(', ')}');
            return;
          }
          showToast(translate('fast_blacklist_saved'));
          close();
        }),
      ],
      onCancel: close,
    );
  });
}

// ---------------------------------------------------------------- peer card menu

/// Extra peer-card menu entries (peer_card.dart). `peer.online` is only known in
/// the lists that track it; elsewhere wake is offered regardless.
List<MenuEntryBase<String>> fastPeerActions(
    BuildContext context, Peer peer, PeerTabIndex tab, EdgeInsets padding) {
  final items = <MenuEntryBase<String>>[];
  if (fastFeatureAvailable(FastFeature.secondScreen) &&
      peer.platform == kPeerPlatformMacOS) {
    items.add(MenuEntryButton<String>(
      childBuilder: (style) =>
          Text(translate('fast_second_screen_menu'), style: style),
      proc: () => showSecondScreenDialog(context, peer, tab),
      padding: padding,
      dismissOnClicked: true,
    ));
  }
  if (gFFI.userModel.userName.value.isNotEmpty) {
    if (!peer.online && fastFeatureAvailable(FastFeature.wake)) {
      items.add(MenuEntryButton<String>(
        childBuilder: (style) => Text(translate('fast_wake'), style: style),
        proc: () => showRemoteWakeDialog(
            peer.id, peer.alias.isNotEmpty ? peer.alias : peer.hostname),
        padding: padding,
        dismissOnClicked: true,
      ));
    }
    if (fastFeatureAvailable(FastFeature.accessRecords)) items.add(MenuEntryButton<String>(
      childBuilder: (style) =>
          Text(translate('fast_access_records'), style: style),
      proc: () => showAccessRecordsDialog(deviceId: peer.id),
      padding: padding,
      dismissOnClicked: true,
    ));
    if (fastFeatureAvailable(FastFeature.updateDevice)) items.add(MenuEntryButton<String>(
      childBuilder: (style) =>
          Text(translate('fast_update_device'), style: style),
      proc: () => showDeviceUpdateDialog(
          peer.id, peer.alias.isNotEmpty ? peer.alias : peer.hostname),
      padding: padding,
      dismissOnClicked: true,
    ));
  }
  return items;
}

// ---------------------------------------------------------------- updates (1.7.0)
//
// FastRustDesk-DESIGN-v1.7-update.md. The `--server` process owns the update
// (it has the device key and runs the heartbeat); the window only asks it, via
// `mainGetCommon('fast-update:<state|check|install|skip>')` (src/fast_update.rs).

const kOptFastUpdateCheck = 'fast-update-check';
const kOptFastUpdateAuto = 'fast-update-auto';
// 1.9 b106: `<build>|<unix secs>`, set before "start service and update"
// restarts this window; the next window installs once the service answers.
const kOptFastUpdateResume = 'fast-update-resume';
const kFastUpdateResumeSecs = 600;

/// Windows with the service stopped: the update cannot run (src/fast_update.rs).
bool _noService(Map s) => s['service'] == false && s['installed'] != false;

Future<void> _startServiceAndUpdate(Map a) async {
  final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
  await bind.mainSetLocalOption(
      key: kOptFastUpdateResume, value: '${a['build']}|$now');
  // Same as the home page's "start service": UAC, then this window restarts.
  await bind.mainSetOption(key: 'stop-service', value: '');
}

Future<Map<String, dynamic>> fastUpdateCommand(String cmd) async {
  try {
    final v = jsonDecode(await bind.mainGetCommon(key: 'fast-update:$cmd'));
    if (v is Map<String, dynamic>) return v;
  } catch (_) {}
  return {};
}

String _notes(Map a) {
  final zh = (a['notes_zh'] ?? '').toString();
  final en = (a['notes_en'] ?? '').toString();
  final lang = bind.mainGetLocalOption(key: 'lang');
  final preferZh = lang.startsWith('zh') ||
      (lang.isEmpty && Platform.localeName.startsWith('zh'));
  return preferZh ? (zh.isNotEmpty ? zh : en) : (en.isNotEmpty ? en : zh);
}

/// Main-window banner: shown when the server offers a newer verified build.
class FastUpdateBanner extends StatefulWidget {
  const FastUpdateBanner({Key? key}) : super(key: key);

  @override
  State<FastUpdateBanner> createState() => _FastUpdateBannerState();
}

class _FastUpdateBannerState extends State<FastUpdateBanner> {
  static bool _checkedThisRun = false;
  Map<String, dynamic> _s = {};
  Timer? _timer;

  @override
  void initState() {
    super.initState();
    // D17 / D19 step 2: let this (user) process see the server's caps once,
    // so a Windows window signed in before proofs existed switches to them.
    if (!_checkedThisRun) bind.mainGetCommon(key: 'fast-caps-refresh');
    // Design A: check once when the window opens, then follow the heartbeat.
    _poll(_checkedThisRun ? 'state' : 'check');
    _checkedThisRun = true;
    _timer = Timer.periodic(const Duration(seconds: 30), (_) => _poll('state'));
    _armResume();
  }

  // 1.9 b106: finish "start service and update" after the restart.
  Timer? _resumeTimer;

  void _armResume() {
    final v = bind.mainGetLocalOption(key: kOptFastUpdateResume);
    if (v.isEmpty) return;
    final parts = v.split('|');
    final ts = parts.length > 1 ? int.tryParse(parts[1]) ?? 0 : 0;
    final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
    if (now - ts > kFastUpdateResumeSecs) {
      bind.mainSetLocalOption(key: kOptFastUpdateResume, value: '');
      return;
    }
    var tries = 0;
    _resumeTimer = Timer.periodic(const Duration(seconds: 5), (t) async {
      if (++tries > 36) {
        t.cancel();
        bind.mainSetLocalOption(key: kOptFastUpdateResume, value: '');
        return;
      }
      final s = await fastUpdateCommand('state');
      if (s['service'] != true || s['available'] is! Map) {
        if (s['service'] == true && tries % 6 == 1) fastUpdateCommand('check');
        return;
      }
      final phase = (s['phase'] ?? '').toString();
      if (['checking', 'downloading', 'waiting', 'installing'].contains(phase)) {
        return;
      }
      t.cancel();
      await bind.mainSetLocalOption(key: kOptFastUpdateResume, value: '');
      await fastUpdateCommand('install');
      if (mounted) {
        showFastUpdateDialog(following: true).then((_) => _poll('state'));
      }
    });
  }

  @override
  void dispose() {
    _timer?.cancel();
    _resumeTimer?.cancel();
    super.dispose();
  }

  void _poll(String cmd) async {
    final s = await fastUpdateCommand(cmd);
    if (mounted) setState(() => _s = s);
  }

  @override
  Widget build(BuildContext context) {
    final a = _s['available'];
    if (_s['enabled'] != true || _s['check'] == false || a is! Map) {
      return const SizedBox.shrink();
    }
    if (a['skipped'] == true &&
        !['downloading', 'waiting', 'installing'].contains(_s['phase'])) {
      return const SizedBox.shrink();
    }
    return Container(
      margin: const EdgeInsets.fromLTRB(0, 20, 0, 0),
      padding: const EdgeInsets.all(16),
      decoration: const BoxDecoration(
          gradient: LinearGradient(colors: [
        Color.fromARGB(255, 0, 113, 255),
        Color.fromARGB(255, 0, 170, 220),
      ])),
      child: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
        Text(
            translate('fast_update_available')
                .replaceAll('{v}', '${a['version']} (${a['build']})'),
            style: const TextStyle(
                color: Colors.white, fontWeight: FontWeight.bold)),
        const SizedBox(height: 10),
        ElevatedButton(
          style: ElevatedButton.styleFrom(
              backgroundColor: Colors.white,
              foregroundColor: const Color.fromARGB(255, 0, 113, 255)),
          onPressed: () => showFastUpdateDialog().then((_) => _poll('state')),
          child: Text(translate('fast_update_details')),
        ),
      ]),
    );
  }
}

String _phaseText(Map s) {
  final phase = (s['phase'] ?? '').toString();
  switch (phase) {
    case 'downloading':
      final total = (s['total'] ?? 0) as num;
      final done = (s['done'] ?? 0) as num;
      final pct = total > 0 ? (done * 100 / total).toStringAsFixed(0) : '0';
      return translate('fast_update_downloading').replaceAll('{p}', pct);
    case 'waiting':
      return translate('fast_update_waiting');
    case 'installing':
      return translate('fast_update_installing');
    case 'checking':
      return translate('fast_update_checking');
    case 'uptodate':
      return translate('fast_update_uptodate');
    case 'failed':
      // D17: the raw error can carry the download URL; it goes to the log only.
      debugPrint('fast update failed: ${s['error'] ?? ''}');
      return translate('fast_update_failed');
  }
  return '';
}

Future<void> showFastUpdateDialog({bool following = false}) async {
  var s = await fastUpdateCommand('state');
  Timer? timer;
  var started = following;
  await gFFI.dialogManager.show((setState, close, ctx) {
    void stop() {
      timer?.cancel();
      close();
    }

    void follow() {
      timer ??= Timer.periodic(const Duration(seconds: 1), (_) async {
        final n = await fastUpdateCommand('state');
        setState(() => s = n);
      });
    }

    if (following) follow();
    final a = s['available'];
    final phase = (s['phase'] ?? '').toString();
    final busy =
        ['checking', 'downloading', 'waiting', 'installing'].contains(phase);
    final noService = _noService(s);
    return CustomAlertDialog(
      title: Text(translate('fast_update_title')),
      content: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 460),
        child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(translate('fast_update_current')
                  .replaceAll('{v}', '${s['version']} (${s['build']})')),
              if (a is Map) ...[
                const SizedBox(height: 6),
                Text(
                    translate('fast_update_new')
                        .replaceAll('{v}', '${a['version']} (${a['build']})'),
                    style: const TextStyle(fontWeight: FontWeight.bold)),
                if (_notes(a).isNotEmpty) ...[
                  const SizedBox(height: 8),
                  ConstrainedBox(
                    constraints: const BoxConstraints(maxHeight: 200),
                    child: SingleChildScrollView(child: Text(_notes(a))),
                  ),
                ],
                const SizedBox(height: 10),
                Text(translate('fast_update_warn'),
                    style: const TextStyle(color: Colors.orange)),
              ],
              if (s['installed'] == false)
                Text(translate('fast_update_portable'),
                    style: const TextStyle(color: Colors.orange)),
              if (noService) ...[
                const SizedBox(height: 6),
                Text(translate('fast_update_no_service'),
                    style: const TextStyle(color: Colors.orange)),
              ],
              if (_phaseText(s).isNotEmpty) ...[
                const SizedBox(height: 10),
                Text(_phaseText(s),
                    style: TextStyle(
                        color: phase == 'failed' ? Colors.red : null)),
              ],
              if (phase == 'downloading' && ((s['total'] ?? 0) as num) > 0)
                Padding(
                    padding: const EdgeInsets.only(top: 6),
                    child: LinearProgressIndicator(
                        value: ((s['done'] ?? 0) as num) /
                            ((s['total'] ?? 1) as num))),
            ]),
      ),
      actions: [
        if (a is Map && !busy && !started)
          dialogButton('fast_update_skip', isOutline: true,
              onPressed: () async {
            await fastUpdateCommand('skip');
            stop();
          }),
        dialogButton(busy || started ? 'Close' : 'fast_update_later',
            isOutline: true, onPressed: stop),
        if (a is Map && !busy && noService)
          dialogButton('fast_update_start_service', onPressed: () async {
            stop();
            await _startServiceAndUpdate(a);
          }),
        if (a is Map && !busy && s['installed'] != false && !noService)
          dialogButton('fast_update_now', onPressed: () async {
            started = true;
            final n = await fastUpdateCommand('install');
            setState(() => s = n);
            follow();
          }),
        if (a is! Map && !busy)
          dialogButton('fast_update_check', onPressed: () async {
            final n = await fastUpdateCommand('check');
            setState(() => s = n);
            follow();
          }),
      ],
      onCancel: stop,
    );
  });
  timer?.cancel();
}

/// Settings card (General page).
class FastUpdateSettings extends StatefulWidget {
  const FastUpdateSettings({Key? key}) : super(key: key);

  @override
  State<FastUpdateSettings> createState() => _FastUpdateSettingsState();
}

class _FastUpdateSettingsState extends State<FastUpdateSettings> {
  Map<String, dynamic> _s = {};

  @override
  void initState() {
    super.initState();
    _load();
  }

  void _load() {
    fastUpdateCommand('state').then((s) {
      if (mounted) setState(() => _s = s);
    });
  }

  Widget _box(String label, String key, bool defaultOn) {
    final v = bind.mainGetOptionSync(key: key);
    final on = defaultOn ? v != 'N' : v == 'Y';
    return CheckboxListTile(
      dense: true,
      contentPadding: EdgeInsets.zero,
      controlAffinity: ListTileControlAffinity.leading,
      value: on,
      title: Text(translate(label)),
      onChanged: (b) async {
        await bind.mainSetOption(
            key: key, value: (b ?? false) ? 'Y' : (defaultOn ? 'N' : ''));
        setState(() {});
      },
    );
  }

  @override
  Widget build(BuildContext context) {
    if (_s.isEmpty) return const SizedBox.shrink();
    // D17: say why updates cannot work here instead of hiding the card. A
    // build without the release key ("no_pubkey", the public source) has no
    // updater at all, so there is nothing to retry or explain to the user.
    final reason = (_s['reason'] ?? '').toString();
    if (_s['enabled'] != true || reason.isNotEmpty) {
      if (reason.isEmpty || reason == 'no_pubkey') return const SizedBox.shrink();
      return Card(
        margin: const EdgeInsets.fromLTRB(12, 12, 12, 0),
        child: Padding(
          padding: const EdgeInsets.fromLTRB(16, 12, 16, 12),
          child: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
            Text(translate('fast_update_settings'),
                style: const TextStyle(fontWeight: FontWeight.bold)),
            const SizedBox(height: 6),
            Text(translate('fast_update_unavailable_$reason'),
                style: const TextStyle(color: Colors.orange)),
            const SizedBox(height: 6),
            Align(
              alignment: Alignment.centerLeft,
              child: OutlinedButton(
                onPressed: () async {
                  bind.mainGetCommon(key: 'fast-caps-refresh');
                  await fastUpdateCommand('check');
                  await Future.delayed(const Duration(seconds: 2));
                  _load();
                },
                child: Text(translate('fast_retry')),
              ),
            ),
          ]),
        ),
      );
    }
    return Card(
      margin: const EdgeInsets.fromLTRB(12, 12, 12, 0),
      child: Padding(
        padding: const EdgeInsets.fromLTRB(16, 12, 16, 12),
        child: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
          Text(translate('fast_update_settings'),
              style: const TextStyle(fontWeight: FontWeight.bold)),
          const SizedBox(height: 6),
          Text(translate('fast_update_current')
              .replaceAll('{v}', '${_s['version']} (${_s['build']})')),
          _box('fast_update_opt_check', kOptFastUpdateCheck, true),
          _box('fast_update_opt_auto', kOptFastUpdateAuto, false),
          Align(
            alignment: Alignment.centerLeft,
            child: OutlinedButton(
              onPressed: () async {
                await fastUpdateCommand('check');
                await Future.delayed(const Duration(seconds: 2));
                await showFastUpdateDialog();
              },
              child: Text(translate('fast_update_check')),
            ),
          ),
        ]),
      ),
    );
  }
}

/// Controller side: what a device runs, and "update it now" (heartbeat push).
void showDeviceUpdateDialog(String id, String name) async {
  final info = await _call('GET', '/api/fast/update/device?id=$id');
  if (info is! Map) return;
  final latest = info['latest'];
  final build = info['build'];
  final canPush = latest is Map &&
      build is num &&
      (latest['build'] as num) > build &&
      info['online'] == true &&
      info['enabled'] == true;
  String line(String k, dynamic v) => '${translate(k)}: ${v ?? '-'}';
  gFFI.dialogManager.show((setState, close, ctx) {
    return CustomAlertDialog(
      title: Text('${translate('fast_update_device')} $name'),
      content: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 420),
        child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(line(
                  'fast_update_dev_running',
                  info['version'] == null
                      ? null
                      : '${info['version']} (${info['build']}) ${info['platform']}')),
              Text(line(
                  'fast_update_dev_latest',
                  latest is Map
                      ? '${latest['version']} (${latest['build']})'
                      : null)),
              if (info['state'] != null)
                Text(line('fast_update_dev_last',
                    '${info['state']} ${info['from_build']}→${info['to_build']} ${_localTime(info['state_at'])} ${info['error'] ?? ''}')),
              if (info['online'] != true)
                Text(translate('fast_err_offline'),
                    style: const TextStyle(color: Colors.orange)),
              if (latest is Map &&
                  build is num &&
                  (latest['build'] as num) <= build)
                Text(translate('fast_update_uptodate')),
            ]),
      ),
      actions: [
        dialogButton('Close', isOutline: !canPush, onPressed: close),
        if (canPush)
          dialogButton('fast_update_push', onPressed: () async {
            if (!await _confirm('fast_update_push',
                translate('fast_update_push_confirm').replaceAll('{name}', name))) {
              return;
            }
            final r = await _call('POST', '/api/fast/update/push', {'id': id});
            if (r is Map && r['queued'] == true) {
              showToast(translate('fast_update_pushed'));
              close();
            }
          }),
      ],
      onCancel: close,
    );
  });
}


// ---------------------------------------------------------------- 110: device name

/// LOCAL FORK (110): option holding the name this device reports to the server;
/// read by the server process (`crate::common::fast_device_name`) and sent in
/// the signed /api/sysinfo as `fast_name`. Empty = use the hostname.
const kOptFastDeviceName = 'fast-device-name';
const kFastDeviceNameMax = 32;

/// Bumped when the name is saved, so the home page label follows at once.
final fastDeviceNameRev = 0.obs;

String fastHostname() {
  try {
    return bind.mainGetCommonSync(key: 'fast-hostname');
  } catch (_) {
    return '';
  }
}

/// Same rule as the Rust side and FastRDServer 1.9.3: no control characters,
/// trimmed, at most [kFastDeviceNameMax] characters.
String cleanFastDeviceName(String s) {
  final noCtl = s.runes
      .where((r) => r >= 0x20 && !(r >= 0x7f && r <= 0x9f))
      .map(String.fromCharCode)
      .join();
  final t = noCtl.trim();
  final chars = t.characters;
  return (chars.length > kFastDeviceNameMax
          ? chars.take(kFastDeviceNameMax).toString()
          : t)
      .trim();
}

/// The text field in Settings -> General. Saves on Enter and when focus
/// leaves. Not tied to the service state: the name is the device's identity,
/// and whichever process serves incoming connections reports it.
class FastDeviceNameField extends StatefulWidget {
  const FastDeviceNameField({Key? key}) : super(key: key);
  @override
  State<FastDeviceNameField> createState() => _FastDeviceNameFieldState();
}

class _FastDeviceNameFieldState extends State<FastDeviceNameField> {
  late final TextEditingController _c;
  final _focus = FocusNode();
  String _saved = '';
  String _host = '';

  @override
  void initState() {
    super.initState();
    _saved = bind.mainGetOptionSync(key: kOptFastDeviceName);
    _host = fastHostname();
    _c = TextEditingController(text: _saved);
    _focus.addListener(() {
      if (!_focus.hasFocus) _save();
    });
  }

  @override
  void dispose() {
    _focus.dispose();
    _c.dispose();
    super.dispose();
  }

  Future<void> _save() async {
    final v = cleanFastDeviceName(_c.text);
    if (v != _c.text) _c.text = v;
    if (v == _saved) return;
    await bind.mainSetOption(key: kOptFastDeviceName, value: v);
    _saved = v;
    fastDeviceNameRev.value++;
    showToast(translate('Successful'));
  }

  @override
  Widget build(BuildContext context) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        TextField(
          controller: _c,
          focusNode: _focus,
          maxLength: kFastDeviceNameMax,
          decoration: InputDecoration(
            isDense: true,
            hintText: _host,
            counterText: '',
          ),
          onSubmitted: (_) => _save(),
        ),
        Text(
          translate('fast_device_name_tip'),
          style: TextStyle(
              fontSize: 12, color: Theme.of(context).hintColor),
        ).marginOnly(top: 6),
      ],
    );
  }
}

/// The name above the ID on the home page: the device name, else the hostname.
class FastDeviceNameLabel extends StatelessWidget {
  const FastDeviceNameLabel({Key? key}) : super(key: key);
  @override
  Widget build(BuildContext context) {
    return Obx(() {
      fastDeviceNameRev.value; // rebuild after a save
      var n = cleanFastDeviceName(
          bind.mainGetOptionSync(key: kOptFastDeviceName));
      if (n.isEmpty) n = fastHostname();
      if (n.isEmpty) return const SizedBox.shrink();
      return Text(
        n,
        maxLines: 1,
        overflow: TextOverflow.ellipsis,
        style: const TextStyle(fontSize: 16, fontWeight: FontWeight.w600),
      );
    });
  }
}
