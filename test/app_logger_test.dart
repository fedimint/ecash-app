import 'dart:io';

import 'package:ecashapp/multimint.dart';
import 'package:ecashapp/utils.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  late Directory dir;
  late File logFile;
  late File previous;

  setUp(() {
    dir = Directory.systemTemp.createTempSync('ecashapp-logger-');
    logFile = File('${dir.path}/ecashapp.txt');
    previous = File('${logFile.path}.1');
    AppLogger.logFileForTesting = logFile;
  });

  tearDown(() {
    AppLogger.logFileForTesting = null;
    dir.deleteSync(recursive: true);
  });

  void fillPastLimit() {
    logFile.writeAsStringSync('x' * AppLogger.maxLogBytes);
  }

  test('a Rust log line rotates an oversized log', () {
    // Rust lines used to append without checking the size, so a chatty Rust
    // side grew the file without bound and nothing in it ever aged out.
    fillPastLimit();

    AppLogger.instance.rustLog(LogLevel.info, 'from rust');

    expect(previous.existsSync(), isTrue);
    expect(previous.lengthSync(), AppLogger.maxLogBytes);
    final current = logFile.readAsStringSync();
    expect(current, contains('[RUST] [INFO] from rust'));
    expect(current.length, lessThan(1024));
  });

  test('a Dart log line rotates an oversized log', () {
    fillPastLimit();

    AppLogger.instance.info('from dart');

    expect(previous.existsSync(), isTrue);
    expect(logFile.readAsStringSync(), contains('[INFO] from dart'));
  });

  test('a log under the limit is appended to, not rotated', () {
    logFile.writeAsStringSync('earlier line\n');

    AppLogger.instance.rustLog(LogLevel.warn, 'later line');

    expect(previous.existsSync(), isFalse);
    final current = logFile.readAsStringSync();
    expect(current, startsWith('earlier line\n'));
    expect(current, contains('[RUST] [WARN] later line'));
  });
}
