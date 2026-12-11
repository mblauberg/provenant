import Foundation

/// The places the sidebar goes. The numbered destinations select with ⌘1 onward; search results appear only
/// after a search. `numbered` is the one declaration of sidebar order: the sidebar rows, the ⌘ shortcuts and
/// the View menu all derive from it.
enum Destination: String, CaseIterable, Identifiable, Sendable {
    case overview, runs, quota, chairs, search

    var id: String { rawValue }

    /// The destinations with a fixed sidebar row and a number shortcut, in order.
    static let numbered: [Destination] = [.overview, .runs, .quota, .chairs]

    var title: String {
        switch self {
        case .overview: "Overview"
        case .runs: "Runs"
        case .quota: "Quota"
        case .chairs: "Chairs & Projects"
        case .search: "Search Results"
        }
    }

    var symbol: String {
        switch self {
        case .overview: "rectangle.grid.2x2"
        case .runs: "bolt.horizontal"
        case .quota: "gauge.with.dots.needle.50percent"
        case .chairs: "person.2"
        case .search: "magnifyingglass"
        }
    }

    /// The digit of the ⌘ shortcut, when it has one.
    var shortcut: Character? { Destination.numbered.firstIndex(of: self).map { Character(String($0 + 1)) } }
}

/// A sidebar row: one per destination.
enum SidebarItem: Hashable, Sendable {
    case overview, runs, quota, chairs, search

    var destination: Destination {
        switch self {
        case .overview: .overview
        case .runs: .runs
        case .quota: .quota
        case .chairs: .chairs
        case .search: .search
        }
    }

    init(_ destination: Destination) {
        switch destination {
        case .overview: self = .overview
        case .runs: self = .runs
        case .quota: self = .quota
        case .chairs: self = .chairs
        case .search: self = .search
        }
    }
}

/// What the window's search field searches.
enum SearchScope: String, CaseIterable, Identifiable, Sendable {
    case prompts, results
    var id: String { rawValue }
    var title: String {
        switch self {
        case .prompts: "Prompts"
        case .results: "Results"
        }
    }
    var part: SearchModel.Part {
        switch self {
        case .prompts: .prompt
        case .results: .result
        }
    }
}
