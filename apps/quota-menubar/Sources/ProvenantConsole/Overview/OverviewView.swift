import ProvenantDesign
import ProvenantKit
import SwiftUI

struct OverviewView: View {
    @Bindable var console: ConsoleModel
    private var reader: Reader<OverviewSnapshot> { console.overview.reader }

    var body: some View {
        Group {
            if let snapshot = reader.value {
                content(snapshot)
            } else if let error = reader.error {
                ErrorPanel("Can’t Read the Overview", message: error) { Task { await console.load(.overview) } }
            } else {
                LoadingPanel("Reading the overview…")
            }
        }
    }

    private func content(_ snapshot: OverviewSnapshot) -> some View {
        let counts = snapshot.overview.counts
        return VStack(spacing: 0) {
            HStack(alignment: .top, spacing: Space.large) {
                Metric(Self.count(counts.running), "Running", symbol: "bolt.horizontal", tone: .active)
                Metric(Self.count(counts.attention), "Needs attention", symbol: "exclamationmark.triangle",
                       tone: (counts.attention ?? 0) > 0 ? .caution : .neutral)
            }
            .padding(Space.large)
            ForEach(Array(snapshot.notices.enumerated()), id: \.offset) { _, notice in
                switch notice {
                case .warning(let text): Notice(text)
                case .info(let text): InfoNotice(text)
                }
            }
            if let error = reader.error { Notice("Refresh failed. \(error)") }
            list(snapshot)
        }
    }

    private func list(_ snapshot: OverviewSnapshot) -> some View {
        List {
            Section("Lanes in progress") {
                if snapshot.overview.lanes.isEmpty {
                    Text(Self.lanesMessage(snapshot.overview.coverage.runs))
                        .foregroundStyle(.secondary)
                }
                ForEach(snapshot.overview.lanes) { lane in
                    Button { console.showAttempt(lane.id) } label: { LaneRow(lane) }
                        .buttonStyle(.plain)
                }
                if let footnote = snapshot.overview.coverage.nestedRunsFootnote {
                    Text(footnote).font(.caption).foregroundStyle(.tertiary)
                }
            }
        }
        .listStyle(.inset)
    }

    /// Only an unreadable store hides run state. `partial` still reports a
    /// valid lower bound, and `empty` is a fresh host with no lanes. A missing
    /// coverage value is unknown state, so it reads as unavailable.
    static func lanesMessage(_ coverage: String?) -> String {
        switch coverage {
        case "complete", "empty": return "No lanes are running."
        case "partial": return "No lanes are running in the observed run state."
        default: return "Run state is unavailable here."
        }
    }

    /// A count, or a dash when the CLI could not count it.
    static func count(_ value: UInt64?) -> String { value.map(String.init) ?? "–" }
}

