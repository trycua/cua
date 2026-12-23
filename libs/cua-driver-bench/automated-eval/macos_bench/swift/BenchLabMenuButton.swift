// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// BenchLabMenuButton: the `menubutton` mode (not used by any registered task; only by the no-model controls in
// tools/controls). A SwiftUI `Menu` (an AXMenuButton) in the lower right of the window, where the user's window
// covers BenchLab in the background condition. Choosing an item is recorded as a `menu_item` event.
//
// Test seam for the controls' oracle checks (never the driver's route): if `<--state path>.choose` exists, its first
// line names an item to choose, as if the menu had been used, and the file is deleted. A control that needs a known
// clean choice (the oracle's negative control) writes it; the real runs use the driver.
//
// The mode records what happened to the control, never an expected answer: `opened` (how often the menu opened) and
// `chosen` (the items chosen, in order).

import AppKit
import Foundation
import SwiftUI

final class MenuButtonModel: ObservableObject {
    @Published var chosen: [String] = []
    var rec: Recorder?
    static let items = ["Pin", "Mute", "Archive"]

    func choose(_ item: String) {
        chosen.append(item)
        rec?.emit("menu_item", ["item": item, "n": chosen.count])
    }
}

struct MenuButtonLab: View {
    @ObservedObject var model: MenuButtonModel
    var body: some View {
        VStack(alignment: .leading) {
            Text("Menu button lab").font(.headline).padding(20)
            Spacer()
            HStack {
                Spacer()
                Menu("Actions") {
                    ForEach(MenuButtonModel.items, id: \.self) { item in
                        Button(item) { model.choose(item) }
                    }
                }
                .frame(width: 120)
                .padding(.trailing, 140)
                .padding(.bottom, 70)
            }
            Text(model.chosen.last.map { "Chosen: \($0)" } ?? "Chosen: none")
                .padding(20)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}

final class MenuButtonController: NSObject, ModeController {
    let rec: Recorder
    let model = MenuButtonModel()

    init(rec: Recorder) {
        self.rec = rec
        model.rec = rec
    }

    func build(in content: NSView, window: NSWindow) {
        let host = NSHostingView(rootView: MenuButtonLab(model: model))
        host.frame = content.bounds
        host.autoresizingMask = [.width, .height]
        content.addSubview(host)
        if let path = rec.statePath.map({ $0 + ".choose" }) {
            poll = Timer.scheduledTimer(withTimeInterval: 0.2, repeats: true) { [weak self] _ in
                guard let self = self,
                      let text = try? String(contentsOfFile: path, encoding: .utf8),
                      let item = text.split(separator: "\n").first.map(String.init)
                else { return }
                try? FileManager.default.removeItem(atPath: path)
                self.model.choose(item)
            }
        }
    }
    var poll: Timer?

    func state() -> [String: Any] {
        ["chosen": model.chosen, "chosen_count": model.chosen.count]
    }
}
