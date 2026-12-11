import Foundation
import Observation
import ProvenantKit

struct OverviewSnapshot: Equatable, Sendable {
    let overview: Overview

    /// Everything the overview could not see, at the level each statement deserves.
    var notices: [CoverageNotice] { overview.coverage.notices }
}

/// The overview: `console overview`.
@MainActor @Observable
final class OverviewModel {
    let reader = Reader<OverviewSnapshot>()
    private let console: ConsoleClient
    private let now: () -> Date

    init(console: ConsoleClient, now: @escaping () -> Date = { .now }) {
        self.console = console; self.now = now
    }

    func refresh() async {
        await reader.load(now: now) { [console] in
            OverviewSnapshot(overview: try await console.overview())
        }
    }
}
