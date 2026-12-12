// The two WidgetKit calls the app needs. WidgetCenter is Swift-only, and the
// app is Rust, so this is built as a small dylib (scripts/build-mac-widget.sh)
// that src-tauri/src/widget.rs loads at run time when it is in the bundle.
import Foundation
import WidgetKit

// Both are called from a Rust thread that lives as long as the app and has
// no autorelease pool of its own, hence the pools.

/// Ask the system to rebuild every Token Counter widget's timeline.
@_cdecl("tc_widget_reload")
public func tcWidgetReload() {
    autoreleasepool {
        WidgetCenter.shared.reloadAllTimelines()
    }
}

/// How many Token Counter widgets the user has placed (desktop and
/// Notification Center); -1 when the system didn't answer.
@_cdecl("tc_widget_count")
public func tcWidgetCount() -> Int32 {
    final class Box: @unchecked Sendable { var value: Int32 = -1 }
    return autoreleasepool {
        let box = Box()
        let done = DispatchSemaphore(value: 0)
        WidgetCenter.shared.getCurrentConfigurations { result in
            if case .success(let widgets) = result { box.value = Int32(clamping: widgets.count) }
            done.signal()
        }
        return done.wait(timeout: .now() + 3) == .success ? box.value : -1
    }
}
