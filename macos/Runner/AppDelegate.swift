import Cocoa
import FlutterMacOS

@main
class AppDelegate: FlutterAppDelegate {
  // `init` rather than `applicationWillFinishLaunching`: FlutterAppDelegate implements the
  // latter without declaring it in its header, so a Swift override would silently replace
  // it (it fixes up the window and menu titles) instead of extending it.
  override init() {
    super.init()
    excludeDocumentsFromBackup()
  }

  override func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
    return true
  }

  override func applicationSupportsSecureRestorableState(_ app: NSApplication) -> Bool {
    return true
  }

  /// The wallet DB (`client.db`) and the plaintext log both live in the sandbox container's
  /// Documents, which Time Machine backs up by default. `client.db` holds the raw BIP39
  /// entropy — it is not in the Keychain — so a backup copies the seed to the backup disk,
  /// encrypted or not. Excluding the directory covers the whole subtree, including anything
  /// added to it later. Mirrors `excludeDocumentsFromICloudBackup` on iOS.
  ///
  /// Runs before the Flutter engine starts, so the flag is set before either artifact is
  /// created, and re-runs every launch so a lost flag heals itself.
  private func excludeDocumentsFromBackup() {
    guard var documents = FileManager.default
      .urls(for: .documentDirectory, in: .userDomainMask).first else { return }
    do {
      var values = URLResourceValues()
      values.isExcludedFromBackup = true
      try documents.setResourceValues(values)
    } catch {
      // Never fatal: a hardening measure must not break the thing it protects.
      NSLog("[ecashapp] failed to exclude Documents from backup: \(error)")
    }
    let excluded = (try? documents.resourceValues(forKeys: [.isExcludedFromBackupKey]))?
      .isExcludedFromBackup ?? false
    NSLog("[ecashapp] Documents excluded from Time Machine backup: \(excluded)")
  }
}
