import 'dart:convert';
import 'dart:io';

import 'package:http/http.dart' as http;
import 'package:http/io_client.dart';

/// FastRustDesk 1.8 (D01): a client that trusts only the compiled-in API CA.
/// Used for the API host alone; other hosts keep the system roots.
http.Client createApiClient(String caPem) {
  final ctx = SecurityContext(withTrustedRoots: false)
    ..setTrustedCertificatesBytes(utf8.encode(caPem));
  return IOClient(HttpClient(context: ctx));
}
