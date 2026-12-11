import ProvenantDesign
import ProvenantKit
import SwiftUI

/// The window: sidebar, the chosen screen, and the attempt inspector. Search, refresh and the inspector are the
/// toolbar; every one of them is also a menu command (see App.swift).
struct ConsoleView: View {
    @Bindable var console: ConsoleModel

    static let sidebarMinimum: CGFloat = 190
    static let inspectorMinimum: CGFloat = 280
    static let windowMinimum: CGFloat = 960

    var body: some View {
        columns
        .searchable(text: $console.searchText, isPresented: $console.searching, prompt: "Search")
        .searchScopes($console.searchScope) {
            ForEach(SearchScope.allCases) { Text($0.title).tag($0) }
        }
        .onSubmit(of: .search) { console.submitSearch() }
        .inspector(isPresented: $console.inspectorShown) {
            AttemptInspector(console: console)
                .inspectorColumnWidth(min: Self.inspectorMinimum, ideal: 360, max: 520)
        }
        .toolbar {
            ToolbarItem {
                Button { Task { await console.refresh() } } label: { Label("Refresh", systemImage: "arrow.clockwise") }
                    .disabled(console.refreshing)
                    .help("Refresh (⌘R)")
            }
            if console.destination == .runs {
                ToolbarItem {
                    Picker("View", selection: Binding(get: { console.runs.mode }, set: { mode in Task { await console.runs.setMode(mode) } })) {
                        ForEach(RunsModel.Mode.allCases) { Label($0.title, systemImage: $0.symbol).tag($0) }
                    }
                    .pickerStyle(.segmented)
                    .help("Show runs as a list or a tree")
                }
            }
            ToolbarItem {
                Button { console.inspectorShown.toggle() } label: { Label("Inspector", systemImage: "sidebar.trailing") }
                    .help("Show or hide the attempt inspector (⌥⌘I)")
            }
        }
        .frame(minWidth: Self.windowMinimum, minHeight: 560)
    }

    @ViewBuilder private var columns: some View {
        NavigationSplitView {
            sidebar
        } detail: {
            screen.navigationTitle(console.destination.title)
        }
    }

    private var sidebar: some View {
        SidebarView(console: console)
            .navigationSplitViewColumnWidth(min: Self.sidebarMinimum, ideal: 220, max: 300)
    }

    @ViewBuilder private var screen: some View {
        switch console.destination {
        case .overview: OverviewView(console: console)
        case .runs: RunsView(console: console)
        case .quota: QuotaView(model: console.quota)
        case .chairs: ChairsView(model: console.chairs, now: console.displayNow)
        case .search: SearchView(console: console)
        }
    }
}
