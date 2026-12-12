// Token Counter on the Mac's desktop and in Notification Center: spend for
// one range, the sparkline, the top models and the Claude and Codex limit
// meters.
//
// The numbers come from this Mac, not from the sync server. The app writes
// the same snapshot it would upload (schema 1, unencrypted) to a file in its
// own app-data folder and asks WidgetKit to reload whenever something on it
// changed (src-tauri/src/widget.rs). The extension is sandboxed; that file's
// folder is the only thing it may read (Widget.entitlements).
import AppIntents
import Darwin
import SwiftUI
import WidgetKit

@main
struct TokenCounterWidgetBundle: WidgetBundle {
    var body: some Widget {
        UsageWidget()
    }
}

// MARK: configuration

enum RangeChoice: String, AppEnum {
    case session, today, week, month, all

    static let typeDisplayRepresentation: TypeDisplayRepresentation = "Range"
    static let caseDisplayRepresentations: [RangeChoice: DisplayRepresentation] = [
        .session: "Current session",
        .today: "Today",
        .week: "This week",
        .month: "This month",
        .all: "All time",
    ]

    var range: UsageRange { UsageRange(rawValue: rawValue) ?? .today }
}

struct RangeIntent: WidgetConfigurationIntent {
    static let title: LocalizedStringResource = "Token Counter"
    static let description = IntentDescription("Choose which range the spend is for.")

    @Parameter(title: "Range", default: .today)
    var range: RangeChoice
}

// MARK: data

enum LocalSnapshot {
    /// The fallback refresh the system is asked for. The app reloads the
    /// widget itself when a number changes; this covers an app that stopped
    /// (the numbers then get their "as of" mark) and a reload that got lost.
    static let refreshEvery: TimeInterval = 15 * 60
    /// How far ahead limit-window resets get their own timeline entry.
    static let resetHorizon: TimeInterval = 12 * 3600

    /// `<app-data>/widget/snapshot.json`, as widget.rs writes it. Inside the
    /// sandbox the home directory is the extension's container, so the real
    /// one comes from the user database.
    static var fileURL: URL {
        let home = getpwuid(getuid()).flatMap { $0.pointee.pw_dir }.map { String(cString: $0) } ?? NSHomeDirectory()
        return URL(fileURLWithPath: home, isDirectory: true)
            .appendingPathComponent("Library/Application Support/claude-code-token-counter/widget/snapshot.json")
    }

    static func read() -> Snapshot? {
        guard let data = try? Data(contentsOf: fileURL) else { return nil }
        return try? Snapshot.parse(data)
    }

    /// Made-up numbers for the widget gallery, dated now so they read as fresh.
    static func sample(now: Date) -> Snapshot? {
        let usage = #"""
        {"rangeLabel":"Today","totalCost":42.5,"totalTokens":61234,"deltaPct":12,
        "sparkline":[1,2,1.5,3,2.2,4,3.1,2.4,3.8,5,4.2,3],
        "sparklineCodex":[0.4,0.3,0.5,0.4,0.6,0.5,0.4,0.6,0.5,0.7,0.6,0.5],
        "byModel":{"claude-opus-5-5":{"in":820,"out":240,"cacheWrite":900,"cacheRead":52000,"cost":27.4},
        "claude-fable-5-2":{"in":90,"out":60,"cacheWrite":300,"cacheRead":4200,"cost":9.8},
        "gpt-6-sol":{"in":400,"out":70,"cacheWrite":0,"cacheRead":2100,"cost":5.3}},"byTool":[]}
        """#
        let json = #"""
        {"schema":1,"generatedAt":"\#(ISO8601DateFormatter().string(from: now))","device":{"name":"Mac"},
        "usage":{"session":\#(usage),"today":\#(usage),"week":\#(usage),"month":\#(usage),"all":\#(usage)},
        "claudeQuota":{"fiveHour":{"usedPct":38,"resetsAt":null},"weekly":{"usedPct":54,"resetsAt":null},"status":"ok","fetchedAt":""},
        "codexQuota":{"fiveHour":{"usedPct":12,"resetsAt":null},"weekly":{"usedPct":61,"resetsAt":null},"status":"ok","fetchedAt":""}}
        """#
        return try? Snapshot.parse(Data(json.utf8))
    }
}

struct Provider: AppIntentTimelineProvider {
    func placeholder(in context: Context) -> UsageEntry {
        let now = Date()
        return UsageEntry(date: now, snapshot: LocalSnapshot.sample(now: now), paired: true, range: .today, checkedAt: now)
    }

    func snapshot(for configuration: RangeIntent, in context: Context) async -> UsageEntry {
        let now = Date()
        let snapshot = LocalSnapshot.read()
        // The gallery shows sample numbers until the app has written real ones.
        if context.isPreview, snapshot == nil { return placeholder(in: context) }
        return UsageEntry(date: now, snapshot: snapshot, paired: true, range: configuration.range.range, checkedAt: now)
    }

    func timeline(for configuration: RangeIntent, in context: Context) async -> Timeline<UsageEntry> {
        let now = Date()
        let snapshot = LocalSnapshot.read()
        let range = configuration.range.range
        // Besides "now": each limit-window reset (its meter drops to 0), and
        // the moment the numbers count as old if nothing reloads the widget.
        var dates = [now] + Dashboard.changeMoments(snapshot, range: range, after: now, within: LocalSnapshot.resetHorizon)
        if snapshot != nil { dates.append(now.addingTimeInterval(Dashboard.widgetUnrefreshed + 1)) }
        return Timeline(
            entries: dates.sorted().map { UsageEntry(date: $0, snapshot: snapshot, paired: true, range: range, checkedAt: now) },
            policy: .after(now.addingTimeInterval(LocalSnapshot.refreshEvery))
        )
    }
}

struct UsageWidget: Widget {
    var body: some WidgetConfiguration {
        AppIntentConfiguration(kind: "TokenCounterUsage", intent: RangeIntent.self, provider: Provider()) { entry in
            FamilyView(entry: entry).containerBackground(.background, for: .widget)
        }
        .configurationDisplayName("Token Counter")
        .description("Spend, models and limits for Claude Code and Codex.")
        .supportedFamilies([.systemSmall, .systemMedium, .systemLarge])
    }
}

private struct FamilyView: View {
    var entry: UsageEntry
    @Environment(\.widgetFamily) private var family

    var body: some View {
        MacWidgetView(entry: entry, family: family)
    }
}
