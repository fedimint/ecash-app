import 'package:ecashapp/db.dart';
import 'package:ecashapp/models.dart';
import 'package:ecashapp/multimint.dart';
import 'package:ecashapp/utils.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  group('MilliSats.toSats', () {
    test('converts millisats to sats correctly', () {
      expect(BigInt.from(1000).toSats, BigInt.from(1));
      expect(BigInt.from(5000).toSats, BigInt.from(5));
      expect(BigInt.from(100000).toSats, BigInt.from(100));
    });

    test('truncates fractional sats', () {
      expect(BigInt.from(1500).toSats, BigInt.from(1));
      expect(BigInt.from(999).toSats, BigInt.zero);
      expect(BigInt.from(1001).toSats, BigInt.from(1));
    });

    test('handles zero', () {
      expect(BigInt.zero.toSats, BigInt.zero);
    });

    test('handles large values', () {
      // 1 BTC = 100,000,000,000 msats
      final oneBtcMsats = BigInt.from(100000000000);
      expect(oneBtcMsats.toSats, BigInt.from(100000000));
    });
  });

  group('threshold', () {
    test('calculates Byzantine threshold correctly', () {
      // 4 peers: max evil = (4-1)/3 = 1, threshold = 4-1 = 3
      expect(threshold(4), 3);

      // 7 peers: max evil = (7-1)/3 = 2, threshold = 7-2 = 5
      expect(threshold(7), 5);

      // 10 peers: max evil = (10-1)/3 = 3, threshold = 10-3 = 7
      expect(threshold(10), 7);

      // 1 peer: max evil = 0, threshold = 1
      expect(threshold(1), 1);

      // 3 peers: max evil = (3-1)/3 = 0, threshold = 3
      expect(threshold(3), 3);
    });
  });

  group('formatBalance', () {
    group('with null msats', () {
      test('returns correct format for each display type', () {
        expect(formatBalance(null, false, BitcoinDisplay.bip177), '₿0');
        expect(formatBalance(null, false, BitcoinDisplay.sats), '0 sats');
        expect(formatBalance(null, false, BitcoinDisplay.nothing), '0');
        expect(formatBalance(null, false, BitcoinDisplay.symbol), '0丰');
      });

      test('returns correct format with showMsats', () {
        expect(formatBalance(null, true, BitcoinDisplay.bip177), '₿0.000');
        expect(formatBalance(null, true, BitcoinDisplay.sats), '0.000 sats');
        expect(formatBalance(null, true, BitcoinDisplay.nothing), '0.000');
        expect(formatBalance(null, true, BitcoinDisplay.symbol), '0.000丰');
      });
    });

    group('with showMsats=false (sats display)', () {
      test('formats sats correctly for BitcoinDisplay.sats', () {
        // 1000 msats = 1 sat
        expect(
          formatBalance(BigInt.from(1000), false, BitcoinDisplay.sats),
          '1 sats',
        );
        // 1,234,567 msats = 1,234 sats (truncated)
        expect(
          formatBalance(BigInt.from(1234567000), false, BitcoinDisplay.sats),
          '1 234 567 sats',
        );
      });

      test('formats sats correctly for BitcoinDisplay.bip177', () {
        expect(
          formatBalance(BigInt.from(1000), false, BitcoinDisplay.bip177),
          '₿1',
        );
        expect(
          formatBalance(BigInt.from(1234567000), false, BitcoinDisplay.bip177),
          '₿1 234 567',
        );
      });

      test('formats sats correctly for BitcoinDisplay.nothing', () {
        expect(
          formatBalance(BigInt.from(1000), false, BitcoinDisplay.nothing),
          '1',
        );
      });

      test('formats sats correctly for BitcoinDisplay.symbol', () {
        expect(
          formatBalance(BigInt.from(1000), false, BitcoinDisplay.symbol),
          '1丰',
        );
      });
    });

    group('with showMsats=true (fractional sats display)', () {
      test('formats with 3 decimal places', () {
        // 1234 msats = 1.234 sats
        expect(
          formatBalance(BigInt.from(1234), true, BitcoinDisplay.sats),
          '1.234 sats',
        );
        // 500 msats = 0.500 sats
        expect(
          formatBalance(BigInt.from(500), true, BitcoinDisplay.sats),
          '0.500 sats',
        );
      });

      test('formats with bip177 prefix', () {
        expect(
          formatBalance(BigInt.from(1234), true, BitcoinDisplay.bip177),
          '₿1.234',
        );
      });

      test('formats with symbol suffix', () {
        expect(
          formatBalance(BigInt.from(1234), true, BitcoinDisplay.symbol),
          '1.234丰',
        );
      });
    });

    group('edge cases', () {
      test('handles zero msats', () {
        expect(
          formatBalance(BigInt.zero, false, BitcoinDisplay.sats),
          '0 sats',
        );
        expect(
          formatBalance(BigInt.zero, true, BitcoinDisplay.sats),
          '0.000 sats',
        );
      });

      test('handles large values with space separators', () {
        // 1 BTC = 100,000,000 sats = 100,000,000,000 msats
        final oneBtcMsats = BigInt.from(100000000) * BigInt.from(1000);
        expect(
          formatBalance(oneBtcMsats, false, BitcoinDisplay.sats),
          '100 000 000 sats',
        );
      });

      test('does not wrap amounts beyond 64 bits', () {
        // Previously formatted via toInt(), which truncates to 64 bits.
        expect(
          formatBalance(
            BigInt.parse('10000000000000000000000'),
            false,
            BitcoinDisplay.sats,
          ),
          '10 000 000 000 000 000 000 sats',
        );
        expect(
          formatBalance(
            BigInt.parse('9223372036854775809'),
            true,
            BitcoinDisplay.sats,
          ),
          '9 223 372 036 854 775.809 sats',
        );
      });

      test('keeps the sign on negative values', () {
        expect(
          formatBalance(BigInt.from(-1234567), false, BitcoinDisplay.sats),
          '-1 234 sats',
        );
        expect(
          formatBalance(BigInt.from(-1234567), true, BitcoinDisplay.sats),
          '-1 234.567 sats',
        );
      });
    });
  });

  group('calculateFiatValue', () {
    test('returns empty string when btcPrice is null', () {
      expect(calculateFiatValue(null, 100000, FiatCurrency.usd), '');
    });

    test('calculates USD correctly with symbol before', () {
      // At $50,000/BTC, 100,000 sats = $50
      expect(calculateFiatValue(50000, 100000, FiatCurrency.usd), '\$50.00');
      // At $50,000/BTC, 1 sat = $0.0005
      expect(calculateFiatValue(50000, 1, FiatCurrency.usd), '\$0.00');
      // At $50,000/BTC, 10,000,000 sats = $5,000
      expect(
        calculateFiatValue(50000, 10000000, FiatCurrency.usd),
        '\$5,000.00',
      );
    });

    test('groups thousands with commas', () {
      // At $50,000/BTC, 1 BTC = $50,000
      expect(
        calculateFiatValue(50000, 100000000, FiatCurrency.usd),
        '\$50,000.00',
      );
      // At $50,000/BTC, 2,000 BTC = $100,000,000
      expect(
        calculateFiatValue(50000, 200000000000, FiatCurrency.usd),
        '\$100,000,000.00',
      );
      // Grouping also applies when the symbol trails the amount
      expect(
        calculateFiatValue(45000, 100000000, FiatCurrency.eur),
        '45,000.00€',
      );
      // Below 1000 stays ungrouped
      expect(calculateFiatValue(50000, 1000000, FiatCurrency.usd), '\$500.00');
    });

    test('calculates EUR correctly with symbol after', () {
      // At €45,000/BTC, 100,000 sats = €45
      expect(calculateFiatValue(45000, 100000, FiatCurrency.eur), '45.00€');
    });

    test('calculates GBP correctly with symbol before', () {
      expect(calculateFiatValue(40000, 100000, FiatCurrency.gbp), '£40.00');
    });

    test('calculates CAD correctly with C\$ prefix', () {
      expect(calculateFiatValue(60000, 100000, FiatCurrency.cad), 'C\$60.00');
    });

    test('calculates CHF correctly with CHF prefix', () {
      expect(calculateFiatValue(55000, 100000, FiatCurrency.chf), 'CHF 55.00');
    });

    test('calculates AUD correctly with A\$ prefix', () {
      expect(calculateFiatValue(70000, 100000, FiatCurrency.aud), 'A\$70.00');
    });

    test('calculates JPY correctly with ¥ prefix', () {
      expect(
        calculateFiatValue(7000000, 100000, FiatCurrency.jpy),
        '¥7,000.00',
      );
    });

    test('handles zero sats', () {
      expect(calculateFiatValue(50000, 0, FiatCurrency.usd), '\$0.00');
    });
  });

  group('calculateSatsFromFiat', () {
    test('returns 0 when btcPrice is null', () {
      expect(calculateSatsFromFiat(null, 10000), 0);
    });

    test('returns 0 when btcPrice is 0', () {
      expect(calculateSatsFromFiat(0, 10000), 0);
    });

    test('calculates sats correctly', () {
      // At $50,000/BTC, $50 = 100,000 sats
      expect(calculateSatsFromFiat(50000, 5000), 100000);
      // At $50,000/BTC, $1 = 2,000 sats
      expect(calculateSatsFromFiat(50000, 100), 2000);
      // At $100,000/BTC, $100 = 100,000 sats
      expect(calculateSatsFromFiat(100000, 10000), 100000);
    });

    test('rounds to nearest sat', () {
      // At $50,000/BTC, $0.01 = 20 sats
      expect(calculateSatsFromFiat(50000, 1), 20);
    });

    test('handles zero fiat amount', () {
      expect(calculateSatsFromFiat(50000, 0), 0);
    });

    test('rounds half up without floating point', () {
      // At $30,000/BTC, $0.01 = 33.3 sats
      expect(calculateSatsFromFiat(30000, 1), 33);
      // At $60,000/BTC, $0.01 = 16.7 sats
      expect(calculateSatsFromFiat(60000, 1), 17);
    });
  });

  group('fiatCentsFromSats', () {
    test('rounds half up to the nearest cent', () {
      // At $50,000/BTC, 1 sat = 0.05¢, 9 sats = 0.45¢, 10 sats = 0.5¢
      expect(fiatCentsFromSats(50000, 1), 0);
      expect(fiatCentsFromSats(50000, 9), 0);
      expect(fiatCentsFromSats(50000, 10), 1);
      expect(fiatCentsFromSats(50000, 100000), 5000);
    });

    test('does not overflow at the total supply', () {
      // price × sats × 100 is ~3e24 here, far beyond int64.
      expect(fiatCentsFromSats(15000000, 2100000000000000), 31500000000000000);
      expect(
        calculateFiatValue(15000000, 2100000000000000, FiatCurrency.jpy),
        '¥315,000,000,000,000.00',
      );
    });
  });

  group('parseFiatCents', () {
    test('parses whole and partial input', () {
      expect(parseFiatCents(null), 0);
      expect(parseFiatCents(''), 0);
      expect(parseFiatCents('12'), 1200);
      expect(parseFiatCents('12.'), 1200);
      expect(parseFiatCents('12.5'), 1250);
      expect(parseFiatCents('12.34'), 1234);
      expect(parseFiatCents('.5'), 50);
      expect(parseFiatCents('0.07'), 7);
    });
  });

  group('fiatCentsToInput', () {
    test('drops only an all-zero fraction', () {
      expect(fiatCentsToInput(0), '0');
      expect(fiatCentsToInput(1200), '12');
      expect(fiatCentsToInput(1230), '12.30');
      expect(fiatCentsToInput(1234), '12.34');
      expect(fiatCentsToInput(5), '0.05');
    });
  });

  group('formatFiatInput', () {
    test('handles empty input', () {
      expect(formatFiatInput('', FiatCurrency.usd), '\$0');
      expect(formatFiatInput('', FiatCurrency.eur), '0€');
    });

    test('formats whole numbers correctly', () {
      expect(formatFiatInput('123', FiatCurrency.usd), '\$123');
      expect(formatFiatInput('123', FiatCurrency.eur), '123€');
    });

    test('preserves partial decimal input during typing', () {
      expect(formatFiatInput('12.', FiatCurrency.usd), '\$12.');
      expect(formatFiatInput('12.5', FiatCurrency.usd), '\$12.5');
      expect(formatFiatInput('12.50', FiatCurrency.usd), '\$12.50');
      // A long fraction stays as typed — grouping it would be nonsense.
      expect(formatFiatInput('1.123456', FiatCurrency.usd), '\$1.123456');
    });

    test('groups thousands with commas while typing', () {
      // No separator below 1000, then one more every three digits.
      expect(formatFiatInput('999', FiatCurrency.usd), '\$999');
      expect(formatFiatInput('1000', FiatCurrency.usd), '\$1,000');
      expect(formatFiatInput('9999', FiatCurrency.usd), '\$9,999');
      expect(formatFiatInput('12345', FiatCurrency.usd), '\$12,345');
      expect(formatFiatInput('999999', FiatCurrency.usd), '\$999,999');
      expect(formatFiatInput('1000000', FiatCurrency.usd), '\$1,000,000');
      expect(formatFiatInput('9999999', FiatCurrency.usd), '\$9,999,999');
      expect(
        formatFiatInput('1000000000', FiatCurrency.usd),
        '\$1,000,000,000',
      );
      // Only the integer part is grouped; decimals are left as typed
      expect(formatFiatInput('1234.5', FiatCurrency.usd), '\$1,234.5');
      expect(formatFiatInput('1234.', FiatCurrency.usd), '\$1,234.');
      expect(formatFiatInput('1234567.89', FiatCurrency.usd), '\$1,234,567.89');
      expect(formatFiatInput('1000000.', FiatCurrency.usd), '\$1,000,000.');
      // Grouping runs before the symbol is attached, so it reads the same
      // whichever side that symbol lands on.
      expect(formatFiatInput('1234567', FiatCurrency.eur), '1,234,567€');
      expect(formatFiatInput('1234.56', FiatCurrency.eur), '1,234.56€');
    });

    test('handles leading decimal', () {
      expect(formatFiatInput('.5', FiatCurrency.usd), '\$0.5');
      expect(formatFiatInput('.123456', FiatCurrency.usd), '\$0.123456');
    });

    test('formats all currencies correctly', () {
      expect(formatFiatInput('100', FiatCurrency.usd), '\$100');
      expect(formatFiatInput('100', FiatCurrency.eur), '100€');
      expect(formatFiatInput('100', FiatCurrency.gbp), '£100');
      expect(formatFiatInput('100', FiatCurrency.cad), 'C\$100');
      expect(formatFiatInput('100', FiatCurrency.chf), 'CHF 100');
      expect(formatFiatInput('100', FiatCurrency.aud), 'A\$100');
      expect(formatFiatInput('100', FiatCurrency.jpy), '¥100');
    });
  });

  group('redactUriForLog', () {
    test('keeps the scheme and host but drops path and query', () {
      final uri = Uri.parse(
        'lnurlw://service.example.com/withdraw?k1=deadbeefsecret&tag=withdrawRequest',
      );

      final redacted = redactUriForLog(uri);

      expect(redacted, startsWith('lnurlw://service.example.com<redacted '));
      expect(redacted, endsWith(' chars>'));
      // The k1 alone is enough to claim the withdrawal.
      expect(redacted, isNot(contains('k1')));
      expect(redacted, isNot(contains('deadbeefsecret')));
      expect(redacted, isNot(contains('withdraw')));
    });

    test('reports the length of the original URI', () {
      // 'lightning:abc' is 13 characters.
      expect(
        redactUriForLog(Uri.parse('lightning:abc')),
        'lightning:<redacted 13 chars>',
      );
    });

    test('omits the host marker when there is no host', () {
      // A bolt11 link is scheme + opaque payload, so there is nothing to keep.
      final uri = Uri.parse('lightning:lnbc10u1pjq8s2spp5abcdef');

      final redacted = redactUriForLog(uri);

      expect(redacted, startsWith('lightning:<redacted '));
      expect(redacted, isNot(contains('//')));
      expect(redacted, isNot(contains('lnbc')));
    });

    test('handles a scheme with nothing after it', () {
      expect(
        redactUriForLog(Uri.parse('lightning:')),
        'lightning:<redacted 10 chars>',
      );
    });

    test('normalizes the scheme to lower case', () {
      expect(
        redactUriForLog(Uri.parse('LIGHTNING:abc')),
        startsWith('lightning:'),
      );
    });

    test('drops userinfo, port and fragment along with the rest', () {
      final uri = Uri.parse('https://user:pw@host.example.com:8443/p?q=1#frag');

      final redacted = redactUriForLog(uri);

      expect(redacted, startsWith('https://host.example.com<redacted '));
      expect(redacted, isNot(contains('user')));
      expect(redacted, isNot(contains('pw')));
      expect(redacted, isNot(contains('8443')));
      expect(redacted, isNot(contains('frag')));
    });
  });

  group('PaymentType.recoveryModule', () {
    test('maps each payment type to the module of the same name', () {
      // The two enums are declared in different orders — PaymentType is
      // lightning, onchain, ecash and RecoveryModule is lightning, ecash,
      // onchain — so a switch written against the ordinal instead of the name
      // would quietly swap the on-chain and ecash bars.
      expect(PaymentType.lightning.recoveryModule, RecoveryModule.lightning);
      expect(PaymentType.onchain.recoveryModule, RecoveryModule.onchain);
      expect(PaymentType.ecash.recoveryModule, RecoveryModule.ecash);
    });

    test('every payment type resolves to a distinct module', () {
      // Two payment types landing on one module would show the same recovery
      // bar under both tabs, which is the bug the per-tab progress map exists
      // to prevent.
      final modules = PaymentType.values.map((t) => t.recoveryModule).toList();

      expect(modules.length, PaymentType.values.length);
      expect(modules.toSet().length, modules.length);
    });

    test('covers every payment type', () {
      // The switch is total, so this is really a guard against a future
      // PaymentType arriving with a default arm bolted on to keep it
      // compiling.
      expect(
        PaymentType.values.map((t) => t.recoveryModule),
        everyElement(isA<RecoveryModule>()),
      );
    });
  });

  group('explorerUrlForNetwork', () {
    test('returns mempool.space URL for bitcoin network', () {
      expect(
        explorerUrlForNetwork('abc123', 'bitcoin'),
        'https://mempool.space/tx/abc123',
      );
    });

    test('returns mutinynet URL for signet network', () {
      expect(
        explorerUrlForNetwork('abc123', 'signet'),
        'https://mutinynet.com/tx/abc123',
      );
    });

    test('returns null for unknown network', () {
      expect(explorerUrlForNetwork('abc123', 'testnet'), null);
      expect(explorerUrlForNetwork('abc123', 'regtest'), null);
    });

    test('returns null for null network', () {
      expect(explorerUrlForNetwork('abc123', null), null);
    });
  });

  group('isValidRelayUri', () {
    test('accepts valid wss URIs', () {
      expect(isValidRelayUri('wss://relay.damus.io'), true);
      expect(isValidRelayUri('wss://nos.lol'), true);
      expect(isValidRelayUri('wss://relay.example.com:443'), true);
    });

    test('accepts ws URIs for local and onion relays', () {
      for (final relay in [
        'ws://localhost:7777',
        'ws://relay.localhost',
        'ws://127.0.0.1:8080',
        'ws://[::1]:7777',
        'ws://10.0.2.2:7777', // Android emulator's host alias
        'ws://192.168.1.10:7777',
        'ws://172.16.0.5',
        'ws://169.254.1.1',
        'ws://100.100.1.1:4848', // CGNAT / Tailscale
        'ws://[fd00::1]:7777',
        'ws://[::ffff:192.168.1.10]:7777',
        'ws://umbrel.local:4848',
        'ws://Relay.LAN',
        'ws://relay.home.arpa',
        'ws://relay.internal',
        'ws://abcdefghijklmnop.onion',
      ]) {
        expect(isValidRelayUri(relay), true, reason: relay);
        expect(isInsecurePublicRelayUri(relay), false, reason: relay);
      }
    });

    test('rejects ws URIs for public relays and explains why', () {
      for (final relay in [
        'ws://relay.damus.io',
        'ws://relay.example.com:80',
        'ws://8.8.8.8:7777',
        'ws://172.32.0.1', // just outside 172.16.0.0/12
        'ws://[2001:db8::1]:7777',
        'ws://[::ffff:8.8.8.8]:7777',
        'ws://local.example.com',
        'ws://relay.lan.example.com',
      ]) {
        expect(isValidRelayUri(relay), false, reason: relay);
        expect(isInsecurePublicRelayUri(relay), true, reason: relay);
      }
    });

    test('accepts wss URIs to local hosts too', () {
      expect(isValidRelayUri('wss://192.168.1.10:7777'), true);
      expect(isInsecurePublicRelayUri('wss://relay.damus.io'), false);
    });

    test('rejects http/https URIs', () {
      expect(isValidRelayUri('https://relay.damus.io'), false);
      expect(isValidRelayUri('http://relay.damus.io'), false);
    });

    test('rejects URIs without a host', () {
      expect(isValidRelayUri('wss:'), false);
      expect(isValidRelayUri('wss://'), false);
    });

    test('rejects empty string', () {
      expect(isValidRelayUri(''), false);
    });

    test('rejects malformed URIs', () {
      expect(isValidRelayUri('not a uri'), false);
      expect(isValidRelayUri('://missing-scheme'), false);
    });

    test('only flags malformed input as invalid, not as insecure', () {
      for (final relay in [
        '',
        'not a uri',
        'https://relay.damus.io',
        'ws://',
      ]) {
        expect(isInsecurePublicRelayUri(relay), false, reason: relay);
      }
    });
  });

  group('getAbbreviatedText', () {
    test('returns full text if 14 chars or less', () {
      expect(getAbbreviatedText('short'), 'short');
      expect(getAbbreviatedText('exactly14char'), 'exactly14char');
    });

    test('abbreviates text longer than 14 chars', () {
      expect(
        getAbbreviatedText('this is a very long text'),
        'this is...ng text',
      );
    });

    test('handles empty string', () {
      expect(getAbbreviatedText(''), '');
    });
  });
}
