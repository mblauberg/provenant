import Foundation
import ProvenantKit

/// The bounded local projection, without artifact bodies.
struct ConsoleOverview: Decodable, Equatable, Sendable {
    struct Lane: Decodable, Equatable, Sendable {
        let projectLabel, taskLabel, attemptId, queuedAt: String?
        let state: String
        let attention: Bool
        /// The graph/node identity the overview also carries; the task label may be just the default node.
        let key: LaneID.Key?

        var title: String? {
            LaneTitle.title(key) ?? taskLabel.flatMap { $0.isEmpty ? nil : $0 }
        }
    }
    struct Counts: Decodable, Equatable, Sendable { let running, attention: Int? }
    struct Coverage: Decodable, Equatable, Sendable { let scope, runs, nestedRuns: String }
    let lanes: [Lane]
    let counts: Counts
    let coverage: Coverage

    private struct Envelope: Decodable {
        let schemaVersion: UInt64
        let command, status: String
        let data: ConsoleOverview?
    }
    static func decode(_ data: Data) throws -> ConsoleOverview {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let envelope = try decoder.decode(Envelope.self, from: data)
        guard envelope.schemaVersion == 2, envelope.command == "console overview", envelope.status == "ok",
              let overview = envelope.data else {
            throw DecodingError.dataCorrupted(.init(codingPath: [], debugDescription: "unexpected overview envelope"))
        }
        return overview
    }
}

extension CLI {
    /// One bounded owner read per refresh, with no per-row subprocesses.
    static func overview(_ cached: Launcher?) -> (Launcher?, Result<ConsoleOverview, Failure>) {
        guard let launcher = cached ?? resolve() else { return (nil, .failure(Failure(message: "provenant was not found"))) }
        do {
            let run = try exec(launcher.url, ["console", "overview", "--json"], path: launcher.path, limit: 20,
                               qos: QOS_CLASS_BACKGROUND)
            let overview = try CLIClient.decode(run, command: "console overview", as: ConsoleOverview.self)
            return (launcher, .success(overview))
        } catch {
            return (launcher, .failure(Failure(message: (error as? ClientError)?.message ?? "Could not read console overview: \(error.localizedDescription)")))
        }
    }
}
