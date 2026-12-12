// Draws the widget at its three sizes, light and dark, into PNGs, without
// WidgetKit or an installed app: for checking a layout change.
//
//   scripts/build-mac-widget.sh preview [out-dir] [snapshot.json] [range]
//
// Without a snapshot file (or with "") it uses the one the app last wrote;
// without that it draws the empty state.
import AppKit
import SwiftUI
import WidgetKit

@MainActor
func render() {
    let args = CommandLine.arguments
    let out = URL(fileURLWithPath: args.count > 1 ? args[1] : "preview", isDirectory: true)
    let home = FileManager.default.homeDirectoryForCurrentUser
    let live = home.appendingPathComponent("Library/Application Support/claude-code-token-counter/widget/snapshot.json")
    let file = args.count > 2 && !args[2].isEmpty ? URL(fileURLWithPath: args[2]) : live
    let range = UsageRange(rawValue: args.count > 3 ? args[3] : "today") ?? .today
    let now = Date()
    let snapshot = (try? Data(contentsOf: file)).flatMap { try? Snapshot.parse($0) }
    try? FileManager.default.createDirectory(at: out, withIntermediateDirectories: true)

    // macOS widget sizes in points (what the system reported on a 5K
    // display, 2026-12), and the default content margin.
    let sizes: [(String, WidgetFamily, CGSize)] = [
        ("small", .systemSmall, CGSize(width: 164, height: 164)),
        ("medium", .systemMedium, CGSize(width: 344, height: 164)),
        ("large", .systemLarge, CGSize(width: 344, height: 344)),
    ]
    for (name, family, size) in sizes {
        for scheme in [ColorScheme.light, .dark] {
            let entry = UsageEntry(date: now, snapshot: snapshot, paired: true, range: range, checkedAt: now)
            let view = MacWidgetView(entry: entry, family: family)
                .padding(16)
                .frame(width: size.width, height: size.height)
                .background(scheme == .dark ? Color(white: 0.11) : Color.white)
                .clipShape(RoundedRectangle(cornerRadius: 28, style: .continuous))
                .padding(12)
                .background(scheme == .dark ? Color(white: 0.3) : Color(white: 0.78))
                .environment(\.colorScheme, scheme)
            let renderer = ImageRenderer(content: view)
            renderer.scale = 2
            guard let image = renderer.nsImage, let tiff = image.tiffRepresentation,
                  let png = NSBitmapImageRep(data: tiff)?.representation(using: .png, properties: [:])
            else { continue }
            let url = out.appendingPathComponent("\(name)-\(scheme == .dark ? "dark" : "light").png")
            try? png.write(to: url)
            print(url.path)
        }
    }
}

@main
enum Preview {
    @MainActor static func main() { render() }
}
