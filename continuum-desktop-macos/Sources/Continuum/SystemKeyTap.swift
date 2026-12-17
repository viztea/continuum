import AppKit
import ApplicationServices

/// Opt-in capture of system shortcuts (⌘Tab, ⌘Space, ⌃←/→ ...) for the
/// remote desktop. macOS acts on these before they reach the app, so a
/// session-level CGEvent tap takes every key event while the stream window
/// is focused and hands it to the stream view instead (⌃⌥⌘ hotkeys still
/// work locally). Needs Accessibility permission.
@MainActor
final class SystemKeyTap {
  /// Returns true when the event was used (it's then swallowed).
  var handler: ((NSEvent) -> Bool)?
  private var tap: CFMachPort?
  private var source: CFRunLoopSource?
  /// macOS's Accessibility prompt is shown at most once per launch.
  private var prompted = false

  var isRunning: Bool { tap != nil }

  /// Is the app allowed to tap keys? With `prompt`, macOS shows its
  /// Accessibility request (once) when it isn't.
  static func trusted(prompt: Bool) -> Bool {
    let key = kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String
    return AXIsProcessTrustedWithOptions([key: prompt] as CFDictionary)
  }

  /// Start tapping; false if Accessibility isn't granted yet.
  @discardableResult
  func start() -> Bool {
    guard tap == nil else { return true }
    guard Self.trusted(prompt: !prompted) else {
      if !prompted {
        NSLog("continuum: system shortcut capture needs Accessibility permission")
      }
      prompted = true
      return false
    }
    let mask: CGEventMask =
      (1 << CGEventType.keyDown.rawValue) | (1 << CGEventType.keyUp.rawValue)
      | (1 << CGEventType.flagsChanged.rawValue)
    guard
      let tap = CGEvent.tapCreate(
        tap: .cgSessionEventTap, place: .headInsertEventTap, options: .defaultTap,
        eventsOfInterest: mask, callback: systemKeyTapCallback,
        userInfo: Unmanaged.passUnretained(self).toOpaque())
    else {
      NSLog("continuum: couldn't create the key event tap")
      return false
    }
    let source = CFMachPortCreateRunLoopSource(nil, tap, 0)
    CFRunLoopAddSource(CFRunLoopGetMain(), source, .commonModes)
    CGEvent.tapEnable(tap: tap, enable: true)
    self.tap = tap
    self.source = source
    NSLog("continuum: capturing system shortcuts")
    return true
  }

  func stop() {
    guard let tap else { return }
    CGEvent.tapEnable(tap: tap, enable: false)
    if let source { CFRunLoopRemoveSource(CFRunLoopGetMain(), source, .commonModes) }
    CFMachPortInvalidate(tap)
    self.tap = nil
    source = nil
    NSLog("continuum: system shortcut capture off")
  }

  fileprivate func handle(_ type: CGEventType, _ event: CGEvent) -> Unmanaged<CGEvent>? {
    switch type {
    case .tapDisabledByTimeout, .tapDisabledByUserInput:
      if let tap { CGEvent.tapEnable(tap: tap, enable: true) }
      return Unmanaged.passUnretained(event)
    default:
      guard let ns = NSEvent(cgEvent: event), handler?(ns) == true else {
        return Unmanaged.passUnretained(event)
      }
      return nil
    }
  }
}

/// The tap's source runs on the main run loop, so this is on the main thread.
private func systemKeyTapCallback(
  proxy: CGEventTapProxy, type: CGEventType, event: CGEvent, userInfo: UnsafeMutableRawPointer?
) -> Unmanaged<CGEvent>? {
  guard let userInfo else { return Unmanaged.passUnretained(event) }
  let tap = Unmanaged<SystemKeyTap>.fromOpaque(userInfo).takeUnretainedValue()
  return MainActor.assumeIsolated { tap.handle(type, event) }
}
