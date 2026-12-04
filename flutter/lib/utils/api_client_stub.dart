import 'package:http/http.dart' as http;

/// Web: the browser owns TLS trust, so the private CA cannot be applied here.
http.Client createApiClient(String caPem) => http.Client();
