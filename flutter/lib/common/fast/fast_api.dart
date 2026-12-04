// FastRustDesk 1.8 (D17): one error model for every FastRDServer call made by
// the UI. The user sees a translated message for a known code; the raw detail
// (which can contain the server URL or a transport error) only goes to the log.

import 'dart:convert';

import 'package:flutter/foundation.dart';

/// Codes the UI has messages for (`fast_err_<code>` translation keys). Anything
/// else is shown as `server_error`.
const kFastErrorCodes = <String>{
  'not_logged_in',
  'forbidden',
  'offline',
  'https_required',
  'login_required',
  'rate_limited',
  'bad_url',
  'bad_ip',
  'server_error',
  'unsupported',
  'transport',
  'fast_api_unavailable',
  'no_mac',
  'no_proxy',
  'already_online',
  'not_found',
  'up_to_date',
  'too_old',
  'unknown_version',
  'disabled',
  'stale_request',
  'self_connect',
};

/// The translation key for an error code.
String fastErrorKey(String? code) =>
    'fast_err_${kFastErrorCodes.contains(code) ? code : 'server_error'}';

class FastResult<T> {
  final bool ok;
  final T? data;
  final String code;
  final String detail;

  const FastResult.success(this.data)
      : ok = true,
        code = '',
        detail = '';
  const FastResult.failure(this.code, [this.detail = ''])
      : ok = false,
        data = null;

  String get errorKey => fastErrorKey(code);

  @override
  String toString() => ok ? 'ok' : 'error $code${detail.isEmpty ? '' : ' ($detail)'}';
}

/// `{"error":"code"}` (1.7 style and most server answers) or
/// `{"error":{"code":..,"detail":..}}` (1.8 user_api). Null when there is none.
FastResult<T>? _errorOf<T>(dynamic e) {
  if (e == null) return null;
  if (e is Map) {
    final code = (e['code'] ?? '').toString();
    return FastResult.failure(
        code.isEmpty ? 'server_error' : code, (e['detail'] ?? '').toString());
  }
  final s = e.toString();
  // A bare word is a code; a sentence is a detail of an unknown failure.
  if (RegExp(r'^[a-z_]+$').hasMatch(s)) return FastResult.failure(s);
  if (s == 'Stale request') return FastResult.failure('stale_request', s);
  return FastResult.failure('server_error', s);
}

String _statusCode(int status) {
  switch (status) {
    case 401:
      return 'not_logged_in';
    case 403:
      return 'forbidden';
    case 404:
      return 'not_found';
    case 426:
      return 'https_required';
    case 429:
      return 'rate_limited';
  }
  return 'server_error';
}

/// Parses what `fast-user-api:` answered: `{"status":n,"body":...}` or a local
/// error. A body carrying `error` is a failure even with HTTP 200 (several
/// endpoints answer 200 with `{"error":...}`).
FastResult<dynamic> parseFastAnswer(dynamic v) {
  if (v is! Map) return const FastResult.failure('transport', 'bad response');
  final local = _errorOf<dynamic>(v['error']);
  if (local != null) return local;
  final body = v['body'];
  if (body is Map && body.containsKey('error')) {
    final e = _errorOf<dynamic>(body['error']);
    if (e != null) return e;
  }
  final status = (v['status'] is num) ? (v['status'] as num).toInt() : 0;
  if (status >= 400) return FastResult.failure(_statusCode(status), '$status');
  return FastResult.success(body);
}

FastResult<dynamic> parseFastAnswerJson(String raw) {
  try {
    return parseFastAnswer(jsonDecode(raw));
  } catch (e) {
    return FastResult.failure('transport', e.toString());
  }
}

void logFastError(String what, FastResult r) {
  if (!r.ok) debugPrint('fast: $what failed: ${r.code} ${r.detail}');
}
