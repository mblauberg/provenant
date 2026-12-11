import ProvenantKit
import SwiftUI

/// The destinations in `Destination.numbered` order, plus search results once a search has run. The order
/// comes from that one declaration, so the rows and the ⌘ shortcuts cannot drift apart.
struct SidebarView: View {
    @Bindable var console: ConsoleModel

    var body: some View {
        List(selection: Binding<SidebarItem?>(get: { console.item }, set: { if let item = $0 { console.select(item) } })) {
            ForEach(Destination.numbered, id: \.self) { destination in
                Label(destination.title, systemImage: destination.symbol)
                    .tag(SidebarItem(destination))
            }
            if !console.search.query.isEmpty {
                Label(Destination.search.title, systemImage: Destination.search.symbol).tag(SidebarItem.search)
            }
        }
        .listStyle(.sidebar)
        .accessibilityLabel("Sections")
    }
}
