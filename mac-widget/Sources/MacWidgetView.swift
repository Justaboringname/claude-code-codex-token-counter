// What the Mac widget draws. Small is the iPhone widget's layout
// (ios-app/Sources/Shared/WidgetViews.swift). Medium puts the top models next
// to the spend; large is the app's window in short: spend, sparkline, the top
// models, then the limits.
import SwiftUI
import WidgetKit

struct MacWidgetView: View {
    var entry: UsageEntry
    /// Passed in (not read from the environment) so Preview/ can lay the
    /// same view out at each size without WidgetKit.
    var family: WidgetFamily

    @Environment(\.colorScheme) private var scheme

    var body: some View {
        if let snapshot = entry.snapshot {
            switch family {
            case .systemLarge:
                LargeView(entry: entry, snapshot: snapshot, theme: Theme(scheme), dark: scheme == .dark)
            case .systemMedium:
                MediumView(entry: entry, snapshot: snapshot, theme: Theme(scheme), dark: scheme == .dark)
            default:
                UsageWidgetView(entry: entry, family: family)
            }
        } else {
            // The app has not written a snapshot yet (never opened since the
            // widget was added, or an older build).
            VStack(alignment: .leading, spacing: 6) {
                Image(systemName: "chart.line.uptrend.xyaxis").font(.system(size: 20)).foregroundStyle(.secondary)
                Text("Open Token Counter").font(.system(size: 13, weight: .medium))
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .leading)
        }
    }
}

// MARK: medium

/// Spend and sparkline on the left, the models that spent the most on the
/// right (the user's call, 2026-12-11: models here, not the limit meters).
private struct MediumView: View {
    var entry: UsageEntry
    var snapshot: Snapshot
    var theme: Theme
    var dark: Bool

    var body: some View {
        let c = WidgetContent(snapshot, range: entry.range, now: entry.date, checkedAt: entry.checkedAt)
        let rows = Dashboard.modelRows(snapshot.usage[entry.range], dark: dark)
        HStack(alignment: .top, spacing: 16) {
            VStack(alignment: .leading, spacing: 0) {
                Headline(content: c, now: entry.date, theme: theme, title: c.label, size: 32, tokensBeside: false)
                Spacer(minLength: 6)
                SparklineView(claude: c.spark.claude, codex: c.spark.codex, claudeColor: theme.claude, codexColor: theme.codex, height: 36)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            if !rows.isEmpty {
                ModelList(rows: rows, atMost: 4, theme: theme, compact: true)
                    .frame(width: 144, alignment: .topLeading)
                    .frame(maxHeight: .infinity, alignment: .center)
            }
        }
    }
}

// MARK: large

private struct LargeView: View {
    var entry: UsageEntry
    var snapshot: Snapshot
    var theme: Theme
    var dark: Bool

    var body: some View {
        let c = WidgetContent(snapshot, range: entry.range, now: entry.date, checkedAt: entry.checkedAt)
        let rows = Dashboard.modelRows(snapshot.usage[entry.range], dark: dark)
        VStack(alignment: .leading, spacing: 0) {
            Headline(content: c, now: entry.date, theme: theme, title: "\(c.label) SPEND", size: 36, tokensBeside: true)
            // Fewer than three models leave room: the chart takes it.
            SparklineView(claude: c.spark.claude, codex: c.spark.codex, claudeColor: theme.claude, codexColor: theme.codex, height: rows.isEmpty ? 150 : rows.count <= 2 ? 80 : 52)
                .padding(.top, 8)
            if !rows.isEmpty {
                ModelList(rows: rows, atMost: 4, theme: theme, compact: false)
                    .padding(.top, 10)
                    .frame(maxHeight: .infinity, alignment: .top)
            } else {
                Spacer(minLength: 0)
            }
            if c.claude != nil || c.codex != nil {
                VStack(spacing: 7) {
                    if let row = c.claude { limits("Claude", row) }
                    if let row = c.codex { limits("Codex", row) }
                }
                .padding(.top, 10)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private func limits(_ title: String, _ row: Dashboard.LimitsRow) -> some View {
        HStack(spacing: 10) {
            Text(title.uppercased())
                .font(.system(size: 10, weight: .semibold))
                .tracking(0.9)
                .foregroundStyle(.secondary)
                .frame(width: 48, alignment: .leading)
            if let p = row.fivePct { meter("5h", p, row) }
            if let p = row.weeklyPct { meter("wk", p, row) }
        }
        .opacity(row.staleAsOf != nil ? 0.55 : 1)
    }

    private func meter(_ label: String, _ pct: Double, _ row: Dashboard.LimitsRow) -> some View {
        HStack(spacing: 6) {
            Text(label).foregroundStyle(.secondary)
            BarTrack(pct: pct, color: row.codex ? theme.codex : theme.claude, track: theme.track, height: 5).widgetAccentable()
            Text(JS.toFixed(pct, 0) + "%").monospacedDigit().frame(minWidth: 30, alignment: .trailing)
        }
        .font(.system(size: 11, weight: .medium))
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("\(row.title), \(label == "5h" ? "5 hour" : "weekly")")
        .accessibilityValue(JS.toFixed(pct, 0) + " percent")
    }
}

// MARK: parts

/// Range label, the amount, then one line: when the numbers are from if they
/// are old (the app stopped writing, or the system has not redrawn the widget
/// for two hours), else the change since yesterday, else the token count.
private struct Headline: View {
    var content: WidgetContent
    var now: Date
    var theme: Theme
    var title: String
    var size: CGFloat
    /// Large: the token count sits beside the amount.
    var tokensBeside: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
                .font(.system(size: 11, weight: .semibold))
                .tracking(0.9)
                .foregroundStyle(.secondary)
                .lineLimit(1)
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(content.money)
                    .font(.system(size: size, weight: .semibold))
                    .tracking(size >= 36 ? -1 : -0.8)
                    .monospacedDigit()
                    .lineLimit(1)
                    .minimumScaleFactor(0.5)
                    .contentTransition(.numericText())
                if tokensBeside {
                    Text(content.tokens)
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .layoutPriority(-1)
                }
            }
            if let since = content.staleSince {
                Label("as of \(Dashboard.asOf(since, now: now))", systemImage: "exclamationmark.triangle")
                    .labelStyle(.titleAndIcon)
                    .font(.system(size: 12, weight: .medium))
                    .foregroundStyle(theme.warn)
                    .lineLimit(1)
                    .minimumScaleFactor(0.8)
            } else if let d = content.delta {
                HStack(spacing: 3) {
                    Image(systemName: d.up ? "arrow.up" : "arrow.down").font(.system(size: 9, weight: .bold))
                    Text(d.text).fontWeight(.semibold).monospacedDigit()
                    Text("vs yesterday").foregroundStyle(Color.secondary)
                }
                .font(.system(size: 12))
                .foregroundStyle(d.up ? theme.deltaUp : theme.deltaDown)
                .lineLimit(1)
                .minimumScaleFactor(0.8)
            } else if !tokensBeside {
                Text(content.tokens).font(.system(size: 12)).foregroundStyle(.secondary).lineLimit(1)
            }
        }
        .accessibilityElement(children: .combine)
    }
}

/// "BY MODEL" and as many of the first `atMost` rows as the height allows.
private struct ModelList: View {
    var rows: [Dashboard.ModelRow]
    var atMost: Int
    var theme: Theme
    /// Medium: smaller type and no share column (the bar shows it).
    var compact: Bool

    var body: some View {
        ViewThatFits(in: .vertical) {
            ForEach(Array(stride(from: min(rows.count, atMost), through: 1, by: -1)), id: \.self) { n in
                list(Array(rows.prefix(n)))
            }
        }
    }

    private func list(_ shown: [Dashboard.ModelRow]) -> some View {
        let text: CGFloat = compact ? 12 : 13
        return VStack(alignment: .leading, spacing: compact ? 6 : 7) {
            Text("BY MODEL")
                .font(.system(size: 10, weight: .semibold))
                .tracking(0.9)
                .foregroundStyle(.secondary)
            ForEach(shown) { row in
                VStack(spacing: compact ? 3 : 4) {
                    HStack(alignment: .firstTextBaseline, spacing: compact ? 5 : 6) {
                        Circle().fill(Color(hex: row.color)).frame(width: compact ? 6 : 7, height: compact ? 6 : 7)
                            .alignmentGuide(.firstTextBaseline) { $0[.bottom] - 1 }
                        Text(row.name).font(.system(size: text, weight: .medium)).lineLimit(1)
                        Spacer(minLength: 4)
                        Text(Fmt.money(row.cost)).font(.system(size: text, weight: .semibold)).monospacedDigit().lineLimit(1).layoutPriority(1)
                        if !compact {
                            Text(JS.toFixed(row.sharePct, 0) + "%")
                                .font(.system(size: 11))
                                .monospacedDigit()
                                .foregroundStyle(.secondary)
                                .frame(minWidth: 30, alignment: .trailing)
                        }
                    }
                    BarTrack(pct: row.sharePct, color: Color(hex: row.color), track: theme.track, height: compact ? 3 : 4).widgetAccentable()
                }
                .accessibilityElement(children: .ignore)
                .accessibilityLabel(row.name)
                .accessibilityValue("\(Fmt.money(row.cost)), \(JS.toFixed(row.sharePct, 0)) percent")
            }
        }
    }
}
