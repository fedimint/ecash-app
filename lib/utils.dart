import 'dart:io';

import 'package:ecashapp/db.dart';
import 'package:ecashapp/extensions/build_context_l10n.dart';
import 'package:ecashapp/lib.dart';
import 'package:ecashapp/multimint.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:path_provider/path_provider.dart';
import 'package:url_launcher/url_launcher.dart';

extension MilliSats on BigInt {
  BigInt get toSats => this ~/ BigInt.from(1000);
}

/// Render a deep link for logging without its payload.
///
/// A deep link routinely carries a one-time credential — an LNURLw `k1` is on
/// its own enough to claim a Boltcard withdrawal, and a `lightning:` link is a
/// full bolt11 invoice. Whoever reads the log would be racing the user for it,
/// so only the scheme and host are ever recorded.
String redactUriForLog(Uri uri) {
  final host = uri.host.isEmpty ? '' : '//${uri.host}';
  return '${uri.scheme}:$host<redacted ${uri.toString().length} chars>';
}

class AppLogger {
  /// Null until [init] runs — before that (and under `flutter test`, which has
  /// no app directories) logging degrades to console only. A diagnostic must
  /// never be the reason a caller dies, and a `late final` here meant any pure
  /// logic that logged could not be unit tested at all.
  static File? _logFile;
  static final AppLogger instance = AppLogger._internal();

  AppLogger._internal();

  static Future<void> init() async {
    final Directory dir;
    if (Platform.isLinux) {
      final appName = kDebugMode ? 'ecash-app-dev' : 'ecash-app';
      final homeDir = Platform.environment['HOME']!;
      dir = Directory('$homeDir/.local/share/$appName');
      if (!await dir.exists()) {
        await dir.create(recursive: true);
      }
    } else {
      dir = await getApplicationDocumentsDirectory();
    }
    final logFile = File('${dir.path}/ecashapp/ecashapp.txt');

    if (!(await logFile.exists())) {
      await logFile.create(recursive: true);
    }
    _logFile = logFile;

    if (Platform.isAndroid) {
      await _deleteLegacyAndroidLog();
    }

    instance.info("Logger initialized. Log file: ${logFile.path}");
  }

  /// Android used to write the log to the app's external files directory,
  /// which other apps with storage permission can read on Android 10 and
  /// older. It now lives in private app storage like on every other platform,
  /// so remove what is left in the old location. Runs every start, which is
  /// a single existence check once the old directory is gone.
  static Future<void> _deleteLegacyAndroidLog() async {
    try {
      final external = await getExternalStorageDirectory();
      if (external == null) return;
      final legacy = Directory('${external.path}/ecashapp');
      if (await legacy.exists()) {
        await legacy.delete(recursive: true);
        instance.info("Deleted the log left in external storage");
      }
    } catch (e) {
      // Best effort: failing to clean up must not stop logging.
      instance.warn("Could not delete the log left in external storage: $e");
    }
  }

  /// Roll over once the log passes this size, keeping one previous generation.
  /// Bounds on-disk history to ~2x this, so a leak that slips through has a
  /// finite lifetime instead of living in the file forever.
  @visibleForTesting
  static const int maxLogBytes = 2 * 1024 * 1024;

  /// Points the logger at [file] without [init]'s platform lookup.
  @visibleForTesting
  static set logFileForTesting(File? file) => _logFile = file;

  void _log(String level, String message) {
    final timestamp = DateTime.now().toIso8601String();
    _write("[$timestamp] [$level] $message");
  }

  /// The single path to the log file, so every line, Dart's or Rust's, goes
  /// through rotation. Rust lines used to append directly and grew the file
  /// without bound.
  void _write(String formatted) {
    debugPrint(formatted);

    final logFile = _logFile;
    if (logFile == null) return;
    _rotateIfOversized();
    logFile.writeAsStringSync(
      "$formatted\n",
      mode: FileMode.append,
      flush: true,
    );
  }

  void _rotateIfOversized() {
    final logFile = _logFile;
    if (logFile == null) return;
    try {
      if (!logFile.existsSync() || logFile.lengthSync() < maxLogBytes) {
        return;
      }
      final previous = File('${logFile.path}.1');
      if (previous.existsSync()) {
        previous.deleteSync();
      }
      logFile.renameSync(previous.path);
      logFile.createSync(recursive: true);
    } catch (_) {
      // Rotation is best-effort; never let it break logging itself.
    }
  }

  /// Delete the log and its rotated generation. Exposed so the user can clear
  /// history without hunting for the file on disk.
  Future<void> clear() async {
    final logFile = _logFile;
    if (logFile == null) return;
    try {
      final previous = File('${logFile.path}.1');
      if (await previous.exists()) {
        await previous.delete();
      }
      if (await logFile.exists()) {
        await logFile.delete();
      }
      await logFile.create(recursive: true);
    } catch (e) {
      debugPrint('Could not clear log file: $e');
    }
  }

  void _rustLog(LogLevel level, String message) {
    String logLevel;
    switch (level) {
      case LogLevel.trace:
        logLevel = "TRACE";
        break;
      case LogLevel.error:
        logLevel = "ERROR";
        break;
      case LogLevel.info:
        logLevel = "INFO";
        break;
      case LogLevel.debug:
        logLevel = "DEBUG";
        break;
      case LogLevel.warn:
        logLevel = "WARN";
        break;
    }

    final timestamp = DateTime.now().toIso8601String();
    _write("[$timestamp] [RUST] [$logLevel] $message");
  }

  void info(String message) => _log("INFO", message);
  void warn(String message) => _log("WARN", message);
  void error(String message) => _log("ERROR", message);
  void debug(String message) => _log("DEBUG", message);
  void rustLog(LogLevel level, String message) => _rustLog(level, message);
}

int threshold(int totalPeers) {
  final maxEvil = (totalPeers - 1) ~/ 3;
  return totalPeers - maxEvil;
}

String formatBalance(
  BigInt? msats,
  bool showMsats,
  BitcoinDisplay bitcoinDisplay,
) {
  final setting = bitcoinDisplay;

  if (msats == null) {
    return switch (setting) {
      BitcoinDisplay.bip177 => showMsats ? '₿0.000' : '₿0',
      BitcoinDisplay.sats => showMsats ? '0.000 sats' : '0 sats',
      BitcoinDisplay.nothing => showMsats ? '0.000' : '0',
      BitcoinDisplay.symbol => showMsats ? '0.000丰' : '0丰',
    };
  }

  // Formatted straight from the BigInt: going through int or double would
  // wrap or round large amounts.
  final sign = msats.isNegative ? '-' : '';
  final abs = msats.abs();
  var formatted = _groupDigits(abs.toSats.toString(), ' ');
  if (showMsats) {
    final remainder = (abs % BigInt.from(1000)).toString().padLeft(3, '0');
    formatted = '$formatted.$remainder';
  }
  formatted = '$sign$formatted';
  return switch (setting) {
    BitcoinDisplay.bip177 => '₿$formatted',
    BitcoinDisplay.sats => '$formatted sats',
    BitcoinDisplay.nothing => formatted,
    BitcoinDisplay.symbol => '$formatted丰',
  };
}

String getAbbreviatedText(String text) {
  if (text.length <= 14) return text;
  return '${text.substring(0, 7)}...${text.substring(text.length - 7)}';
}

String calculateFiatValue(int? btcPrice, int sats, FiatCurrency fiatCurrency) {
  if (btcPrice == null) return '';

  // btcPrice is fetched from mempool.space API for the specific currency
  final cents = fiatCentsFromSats(btcPrice, sats);
  final (symbol, symbolPosition) = _fiatSymbol(fiatCurrency);

  final whole = _groupDigits((cents ~/ 100).toString(), ',');
  final fraction = (cents % 100).toString().padLeft(2, '0');
  final formattedValue = '$whole.$fraction';
  return symbolPosition == 'before'
      ? '$symbol$formattedValue'
      : '$formattedValue$symbol';
}

(String, String) _fiatSymbol(FiatCurrency fiatCurrency) =>
    switch (fiatCurrency) {
      FiatCurrency.usd => ('\$', 'before'),
      FiatCurrency.eur => ('€', 'after'),
      FiatCurrency.gbp => ('£', 'before'),
      FiatCurrency.cad => ('C\$', 'before'),
      FiatCurrency.chf => ('CHF ', 'before'),
      FiatCurrency.aud => ('A\$', 'before'),
      FiatCurrency.jpy => ('¥', 'before'),
    };

/// Groups a run of digits with [separator] every three places: a space for
/// sats in [formatBalance], a comma for fiat amounts.
String _groupDigits(String digits, String separator) {
  final buffer = StringBuffer();
  for (var i = 0; i < digits.length; i++) {
    if (i > 0 && (digits.length - i) % 3 == 0) buffer.write(separator);
    buffer.write(digits[i]);
  }
  return buffer.toString();
}

final _satsPerBtc = BigInt.from(100000000);

/// Converts sats to fiat cents at [btcPrice] (whole fiat units per BTC),
/// rounding half up. Integer arithmetic throughout so the fiat shown always
/// corresponds to the sats sent; BigInt because price × sats overflows int64
/// near the total supply.
int fiatCentsFromSats(int btcPrice, int sats) {
  final numerator =
      BigInt.from(btcPrice) * BigInt.from(sats) * BigInt.from(100);
  return ((numerator + _satsPerBtc ~/ BigInt.two) ~/ _satsPerBtc).toInt();
}

/// Converts fiat cents to satoshis at [btcPrice], rounding half up.
/// Returns 0 if btcPrice is null or zero to avoid division errors.
int calculateSatsFromFiat(int? btcPrice, int fiatCents) {
  if (btcPrice == null || btcPrice == 0) return 0;
  final price = BigInt.from(btcPrice);
  // sats = cents / 100 * 1e8 / price
  final numerator = BigInt.from(fiatCents) * BigInt.from(1000000);
  return ((numerator + price ~/ BigInt.two) ~/ price).toInt();
}

/// Parses the number pad's raw fiat input ("12", "12.", "12.5", ".5") into
/// cents without going through double. Digits past the second decimal place
/// are ignored; the number pad never produces them.
int parseFiatCents(String? input) {
  if (input == null || input.isEmpty) return 0;
  final parts = input.split('.');
  final whole = parts[0].isEmpty ? 0 : int.tryParse(parts[0]) ?? 0;
  final fractionDigits =
      parts.length > 1 ? parts[1].padRight(2, '0').substring(0, 2) : '00';
  return whole * 100 + (int.tryParse(fractionDigits) ?? 0);
}

/// Renders cents as editable number pad input: "12.34", "12.30", or "12"
/// when there are no cents, so the user can keep typing.
String fiatCentsToInput(int cents) {
  final whole = cents ~/ 100;
  final fraction = cents % 100;
  if (fraction == 0) return '$whole';
  return '$whole.${fraction.toString().padLeft(2, '0')}';
}

/// Formats a raw fiat input string for display with currency symbol.
/// Handles partial input like "12." or "12.5" during typing.
String formatFiatInput(String rawFiatInput, FiatCurrency fiatCurrency) {
  if (rawFiatInput.isEmpty) rawFiatInput = '0';

  final (symbol, symbolPosition) = _fiatSymbol(fiatCurrency);

  // Handle partial decimal input (user typed "12." or "12.5")
  String formattedValue;
  if (rawFiatInput.contains('.')) {
    final parts = rawFiatInput.split('.');
    final intPart = parts[0].isEmpty ? '0' : parts[0];
    final decPart = parts.length > 1 ? parts[1] : '';
    // Group the integer part, but show decimals as-is during typing
    formattedValue = '${_groupDigits(intPart, ',')}.$decPart';
  } else {
    formattedValue = _groupDigits(rawFiatInput, ',');
  }

  return symbolPosition == 'before'
      ? '$symbol$formattedValue'
      : '$formattedValue$symbol';
}

Future<Map<FiatCurrency, int>> fetchAllBtcPrices() async {
  try {
    final pricesList = await getAllBtcPrices();
    if (pricesList == null) {
      AppLogger.instance.warn("getAllBtcPrices returned null");
      return {};
    }

    // Convert List of tuples to Map
    final result = <FiatCurrency, int>{};
    for (final entry in pricesList) {
      result[entry.$1] = entry.$2.toInt();
    }
    return result;
  } catch (e) {
    AppLogger.instance.error("Error fetching all prices: $e");
    return {};
  }
}

String? explorerUrlForNetwork(String txid, String? network) {
  switch (network) {
    case 'bitcoin':
      return 'https://mempool.space/tx/$txid';
    case 'signet':
      return 'https://mutinynet.com/tx/$txid';
    default:
      return null;
  }
}

/// Asks the user to approve an action that reaches a third party, returning
/// whether they agreed.
///
/// Dismissing the dialog returns false, so the caller only proceeds on an
/// explicit yes — never on a back gesture or a tap outside.
Future<bool> confirmExternalRequest(
  BuildContext context, {
  required String title,
  required String body,
  required String confirmLabel,
}) async {
  final confirmed = await showDialog<bool>(
    context: context,
    builder:
        (context) => AlertDialog(
          title: Text(title),
          content: Text(body),
          actions: [
            TextButton(
              onPressed: () => Navigator.of(context).pop(false),
              child: Text(context.l10n.cancel),
            ),
            TextButton(
              onPressed: () => Navigator.of(context).pop(true),
              child: Text(confirmLabel),
            ),
          ],
        ),
  );

  return confirmed == true;
}

Future<void> showExplorerConfirmation(BuildContext context, Uri url) async {
  final confirmed = await confirmExternalRequest(
    context,
    title: context.l10n.externalLinkWarning,
    body: context.l10n.externalLinkBody,
    confirmLabel: context.l10n.confirm,
  );

  if (confirmed && await canLaunchUrl(url)) {
    await launchUrl(url, mode: LaunchMode.externalApplication);
  }
}

/// A relay URL the app will accept: `wss://` anywhere, or plain `ws://` only
/// for a local or `.onion` relay. Mirrors `check_relay_url` in
/// `rust/ecashapp/src/nostr.rs`, which is the real boundary; this only lets the
/// input field say why a URL is refused before the user submits it.
bool isValidRelayUri(String input) {
  final uri = _parseRelayUri(input);
  if (uri == null) return false;
  return uri.scheme == 'wss' || _isLocalRelayHost(uri.host);
}

/// True for a well-formed `ws://` URL to a public host, which
/// [isValidRelayUri] refuses only because it is unencrypted. Lets the input
/// field explain that, rather than just disabling the add button.
bool isInsecurePublicRelayUri(String input) {
  final uri = _parseRelayUri(input);
  return uri != null && uri.scheme == 'ws' && !_isLocalRelayHost(uri.host);
}

Uri? _parseRelayUri(String input) {
  if (input.isEmpty) return null;
  final Uri uri;
  try {
    uri = Uri.parse(input);
  } catch (_) {
    return null;
  }
  if ((uri.scheme != 'wss' && uri.scheme != 'ws') || uri.host.isEmpty) {
    return null;
  }
  return uri;
}

const _localRelayDomainSuffixes = [
  '.localhost',
  '.local',
  '.lan',
  '.home.arpa',
  '.internal',
  '.onion',
];

/// Hosts where plaintext `ws://` never crosses the public internet, or is
/// already encrypted (Tor). Same set as nostr-sdk's `RelayUrl::is_local_addr`
/// plus the suffixes in `LOCAL_RELAY_DOMAIN_SUFFIXES`.
bool _isLocalRelayHost(String host) {
  final lower = host.toLowerCase();
  if (lower == 'localhost' ||
      _localRelayDomainSuffixes.any((suffix) => lower.endsWith(suffix))) {
    return true;
  }
  final address = InternetAddress.tryParse(lower);
  if (address == null) return false;
  final bytes = address.rawAddress;
  if (address.type == InternetAddressType.IPv4) {
    return _isLocalIPv4(bytes);
  }
  // ::ffff:a.b.c.d is an IPv4 address in disguise.
  final isV4Mapped =
      bytes.sublist(0, 10).every((b) => b == 0) &&
      bytes[10] == 0xff &&
      bytes[11] == 0xff;
  if (isV4Mapped) return _isLocalIPv4(bytes.sublist(12));
  return address.isLoopback ||
      bytes.every((b) => b == 0) || // ::
      (bytes[0] & 0xfe) == 0xfc || // fc00::/7 unique local
      (bytes[0] == 0xfe && (bytes[1] & 0xc0) == 0x80); // fe80::/10 link-local
}

bool _isLocalIPv4(List<int> b) {
  return b[0] == 127 || // loopback
      b[0] == 10 || // private, incl. the Android emulator's 10.0.2.2
      (b[0] == 172 && (b[1] & 0xf0) == 16) || // 172.16.0.0/12
      (b[0] == 192 && b[1] == 168) || // 192.168.0.0/16
      (b[0] == 169 && b[1] == 254) || // link-local
      (b[0] == 100 && (b[1] & 0xc0) == 64) || // CGNAT, used by Tailscale
      b.every((x) => x == 0) || // 0.0.0.0
      b.every((x) => x == 255); // broadcast
}

bool get isMobile {
  return defaultTargetPlatform == TargetPlatform.iOS ||
      defaultTargetPlatform == TargetPlatform.android ||
      kIsWeb;
}
