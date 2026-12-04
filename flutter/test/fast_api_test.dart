// FastRustDesk 1.8 (D17): error model of the FastRDServer calls.
import 'package:flutter_hbb/common/fast/fast_api.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  group('fastErrorKey', () {
    test('known codes map to their key', () {
      expect(fastErrorKey('rate_limited'), 'fast_err_rate_limited');
      expect(fastErrorKey('not_logged_in'), 'fast_err_not_logged_in');
      expect(fastErrorKey('bad_url'), 'fast_err_bad_url');
    });
    test('unknown or missing codes are a server error', () {
      expect(fastErrorKey('something_new'), 'fast_err_server_error');
      expect(fastErrorKey(null), 'fast_err_server_error');
      expect(fastErrorKey(''), 'fast_err_server_error');
    });
  });

  group('parseFastAnswer', () {
    test('success carries the body', () {
      final r = parseFastAnswer({
        'status': 200,
        'body': {'items': [1, 2]}
      });
      expect(r.ok, isTrue);
      expect((r.data as Map)['items'], [1, 2]);
    });

    test('1.8 local error object keeps the detail out of the key', () {
      final r = parseFastAnswer({
        'error': {
          'code': 'transport',
          'detail': 'error sending request for url (https://rd.example.com:41120/api/fast/audit)'
        }
      });
      expect(r.ok, isFalse);
      expect(r.code, 'transport');
      expect(r.errorKey, 'fast_err_transport');
      expect(r.errorKey.contains('http'), isFalse);
      expect(r.detail, contains('rd.example.com'));
    });

    test('1.7 style string codes still work', () {
      expect(parseFastAnswer({'error': 'not_logged_in'}).code, 'not_logged_in');
      expect(parseFastAnswer({'error': 'fast_api_unavailable'}).errorKey,
          'fast_err_fast_api_unavailable');
    });

    test('a sentence is an unknown failure, kept only as detail', () {
      final r = parseFastAnswer({'error': 'connection refused (os error 61)'});
      expect(r.code, 'server_error');
      expect(r.detail, contains('refused'));
    });

    test('an error in the body fails even with HTTP 200', () {
      final r = parseFastAnswer({
        'status': 200,
        'body': {
          'error': 'bad_ip',
          'items': ['1.2.3']
        }
      });
      expect(r.ok, isFalse);
      expect(r.code, 'bad_ip');
    });

    test('server error objects in the body', () {
      final r = parseFastAnswer({
        'status': 400,
        'body': {'error': 'bad_url', 'detail': 'resolves to a private address', 'index': 1}
      });
      expect(r.code, 'bad_url');
    });

    test('HTTP status without a body error', () {
      expect(parseFastAnswer({'status': 429, 'body': ''}).code, 'rate_limited');
      expect(parseFastAnswer({'status': 401, 'body': ''}).code, 'not_logged_in');
      expect(parseFastAnswer({'status': 426, 'body': ''}).code, 'https_required');
      expect(parseFastAnswer({'status': 502, 'body': 'Bad Gateway'}).code, 'server_error');
    });

    test('garbage', () {
      expect(parseFastAnswer('nope').code, 'transport');
      expect(parseFastAnswerJson('{not json').code, 'transport');
    });

    test('stale login wording maps to its own message', () {
      expect(parseFastAnswer({'error': 'Stale request'}).code, 'stale_request');
    });
  });
}
