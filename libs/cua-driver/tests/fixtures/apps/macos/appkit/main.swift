// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

// CuaTestHarness.AppKit — deterministic Cocoa AppKit host app for the
// cua-driver-rs test harness. Mirrors the role of CuaTestHarness.Wpf.
//
// Single-file Swift, compiled with swiftc against AppKit. Wrapped in a
// minimal .app bundle by build.sh so AX / TCC behaves like a real app.
//
// Scenarios covered (see ../scenarios/scenarios.json `appkit` section):
//   counter        — NSButton increments NSTextField counter
//   text_body      — NSTextField with the shared HARNESS_TEXT_MARKER_v1
//   text_input     — NSTextField with a mirror label for type_text / set_value
//                    and an opt-in controlled child-process command oracle
//   click_target   — NSButton (AX-addressable) records click/double_click/right_click
//   slider         — NSSlider drives drag / set_value (slider_value=)
//   checkable_controls — NSButton checkbox (agreed=)
//   erroring_toggles — opt-in (CUA_APPKIT_ERRORING_TOGGLES=1): two checkboxes
//                    whose accessibility press raises, so AppKit answers AXPress
//                    with an AX error; one toggles before raising (#3835)
//   disabled_control — opt-in (CUA_APPKIT_DISABLED_CONTROL=1): a disabled
//                    checkbox (disabled_checked=) for enablement reads (#3949),
//                    and a button and field enabled only while the app is
//                    active (active_only=, activations=) for the
//                    post-activation re-read
//   context_menu   — NSButton + NSMenu (Cut/Copy/Paste → menu_action=)
//   popup_select   — NSPopUpButton (Design/Research/Finance → popup_value=)
//                    CUA_APPKIT_POPUP_APPLY=1 uses priority choices and a
//                    button that records the selection at the instant of Apply.
//   scroll_target  — NSScrollView with a tall body and offset label
//   ns_menubar     — main menu item with known title (Mac-specific)
//   exit           — NSButton terminates the app
//   save_sheet     — opt-in (CUA_APPKIT_SAVE_SHEET=1): a button that opens an
//                    NSSavePanel as a sheet on the main window; the label
//                    records what the panel returned (#3351, #4392). Also
//                    adds Window > Record Command (ctrl+cmd+J), a menu
//                    command that stays enabled under the sheet (#10054)
//   jev_use_tasks  — opt-in (CUA_APPKIT_TASK_STATE=<path>): a labeled Note
//                    field with a Save button and Small/Medium/Large radio
//                    buttons, plus an app-owned JSON state file rewritten on
//                    every counter, checkbox, size, and save change. Ordinary
//                    launches do not add these controls or write any file.
//                    CUA_APPKIT_TASK_DENSITY=12|24 (task mode only) also adds
//                    benign distractor controls in a sidebar before them, for
//                    measuring jev-use accuracy at larger candidate sets.
//
// AX identifiers (via `setAccessibilityIdentifier(_:)`) match the IDs in
// scenarios.json. Window title is set to "CuaTestHarness AppKit" so the
// Rust tests can find it via NSWorkspace / accessibility queries.

import AppKit

// MARK: - Constants (must match ../scenarios/scenarios.json `appkit`)
let kWindowTitle = "CuaTestHarness AppKit"
let kWindowAID = "wnd-main"
let kIncrementButtonAID = "btn-increment"
let kCounterLabelAID = "lbl-counter"
let kResetButtonAID = "btn-reset"
let kTextBodyAID = "txt-body"
let kTextBodyMarker = "HARNESS_TEXT_MARKER_v1"
let kTextInputAID = "txt-input"
let kTextInputMirrorAID = "lbl-input-mirror"
let kTextInputCommitAID = "lbl-input-commit"
let kClickTargetAID = "btn-clicktarget"
let kLastActionAID = "lbl-last-action"
let kClickCountAID = "lbl-click-count"
let kSliderAID = "sld-value"
let kSliderValueAID = "lbl-slider-value"
let kCheckboxAID = "chk-agree"
let kCheckStateAID = "lbl-chk-state"
let kErroringTogglesEnv = "CUA_APPKIT_ERRORING_TOGGLES"
let kActsThenErrorsAID = "chk-acts-then-errors"
let kErrorsOnlyAID = "chk-errors-only"
let kErroringTogglesStateAID = "lbl-erroring-toggles"
let kDisabledControlEnv = "CUA_APPKIT_DISABLED_CONTROL"
let kDisabledCheckboxAID = "chk-disabled"
let kDisabledStateAID = "lbl-disabled-state"
let kActiveOnlyButtonAID = "btn-active-only"
let kActiveOnlyFieldAID = "txt-active-only"
let kActiveOnlyStateAID = "lbl-active-only"
let kActivationsAID = "lbl-activations"
let kSelectionStateAID = "lbl-selection-state"
let kRowHelpGroupAID = "grp-row-help"
let kRowHelpGroupStateAID = "lbl-group-state"
let kUnlabeledActionGroupAID = "grp-unlabeled-action"
let kUnlabeledActionStateAID = "lbl-unlabeled-action-state"
let kContextButtonAID = "btn-context"
let kMenuActionAID = "lbl-menu-action"
let kPopupAID = "pop-team"
let kPopupValueAID = "lbl-popup-value"
let kScrollerAID = "scroll-tall"
let kScrollOffsetAID = "lbl-scroll-offset"
let kAccelCountAID = "lbl-accel-count"
let kScrollTopMarker = "SCROLL_TOP_MARKER_v1"
let kScrollBottomMarker = "SCROLL_BOTTOM_MARKER_v1"
let kExitButtonAID = "btn-exit"
let kMenuItemTitle = "Harness Test Item"
let kSecondaryWindowTitle = "CuaTestHarness AppKit Secondary"
let kSheetWindowTitle = "CuaTestHarness AppKit Sheet"
let kSheetInputAID = "txt-sheet"
let kFloatingWindowTitle = "CuaTestHarness AppKit Floating"
let kSaveSheetEnv = "CUA_APPKIT_SAVE_SHEET"
let kSaveSheetButtonAID = "btn-save-sheet"
let kSaveSheetStateAID = "lbl-save-sheet"
let kSaveSheetDefaultName = "harness-untitled"
let kTaskStateEnv = "CUA_APPKIT_TASK_STATE"
let kTaskStateSchema = "cua.appkit_task_state_v1"
let kNoteFieldAID = "txt-note"
let kSaveNoteButtonAID = "btn-save-note"
let kSizeOptions = ["Small", "Medium", "Large"]
let kTaskDensityEnv = "CUA_APPKIT_TASK_DENSITY"
// Opt-in distractor controls (#4312). The labels are benign (no risky-action
// phrase) and match the GTK3 harness, so candidate IDs agree across platforms.
// Some are unrelated to every task; some are close to a task control ("Save
// draft", "Increase font size", "Note title", "Large icons"). Density 12 uses
// the first entries of each list; density 24 uses all of them.
let kDistractorButtons = [
    "New folder", "Refresh", "Undo", "Redo", "Zoom in", "Zoom out", "Save draft",
    "Increase font size", "Copy link", "Duplicate", "Rename", "Print preview", "Export PDF",
    "Import", "Bold", "Italic", "Underline", "Align left", "Align center", "Align right",
    "Insert table", "Insert image", "Spell check", "Word count", "Show sidebar", "Help",
]
let kDistractorCheckboxes = [
    "Show ruler", "Show previews", "Word wrap", "Auto-save", "Line numbers", "Dark mode",
    "Show hidden files", "Sync on startup", "Compact layout", "Show status bar",
    "Remember window size", "Check spelling as you type",
]
let kDistractorRadioGroups = [
    ["Light", "Dark", "System"],
    ["List", "Grid", "Columns"],
    ["Name", "Date", "Kind"],
    ["Small icons", "Medium icons", "Large icons"],
]
let kDistractorFields = ["Search", "Note title"]
// density -> (buttons, checkboxes, radio groups, text fields)
let kDensityCounts: [Int: (Int, Int, Int, Int)] = [12: (8, 3, 1, 1), 24: (26, 12, 4, 2)]
let kDistractorPanelWidth: CGFloat = 600

/// The opt-in distractor density in task mode: nil, 12, or 24. Anything else
/// is a launch error, so a measurement never runs at an unintended density.
func taskDensityFromEnvironment() -> Int? {
    let env = ProcessInfo.processInfo.environment
    guard env[kTaskStateEnv] != nil,
          let raw = env[kTaskDensityEnv]?.trimmingCharacters(in: .whitespaces), !raw.isEmpty
    else { return nil }
    guard let density = Int(raw), kDensityCounts[density] != nil else {
        fputs("\(kTaskDensityEnv) must be 12 or 24, not \(raw)\n", stderr)
        exit(2)
    }
    return density
}

final class HelpfulGroupView: NSView {
    var onPress: () -> Void = {}
    var onCustomAction: () -> Void = {}

    private lazy var pinAction = NSAccessibilityCustomAction(name: "Pin Row", handler: { [weak self] in
        self?.onCustomAction()
        return true
    })

    override func accessibilityCustomActions() -> [NSAccessibilityCustomAction]? {
        [pinAction]
    }

    override func isAccessibilityElement() -> Bool { true }

    override func accessibilityRole() -> NSAccessibility.Role? { .group }

    override func accessibilityLabel() -> String? { "row detail" }

    override func accessibilityHelp() -> String? {
        "To mark the row as done, press Control-Option-Space."
    }

    override func accessibilityActionNames() -> [NSAccessibility.Action] { [.press] }

    override func accessibilityPerformPress() -> Bool {
        onPress()
        return true
    }
}

/// A group kept only for its help: no name, no value and no action, so the
/// snapshot shows it as an unindexed row that carries the help.
final class HelpOnlyGroupView: NSView {
    override func isAccessibilityElement() -> Bool { true }

    override func accessibilityRole() -> NSAccessibility.Role? { .group }

    override func accessibilityHelp() -> String? {
        "Rows sync when the window closes."
    }

    override func accessibilityActionNames() -> [NSAccessibility.Action] { [] }
}

/// A group with no name, value or help whose only action is an app's custom
/// action: the snapshot must still publish it so the action is reachable by
/// name or envelope (#7714).
final class UnlabeledActionGroupView: NSView {
    var onCustomAction: () -> Void = {}

    private lazy var archiveAction = NSAccessibilityCustomAction(name: "Archive Row", handler: { [weak self] in
        self?.onCustomAction()
        return true
    })

    override func accessibilityCustomActions() -> [NSAccessibilityCustomAction]? {
        [archiveAction]
    }

    override func isAccessibilityElement() -> Bool { true }

    override func accessibilityRole() -> NSAccessibility.Role? { .group }

    override func accessibilityActionNames() -> [NSAccessibility.Action] { [] }
}

// MARK: - Controller

final class HarnessWindowController: NSObject, NSTextFieldDelegate, NSTableViewDataSource, NSTableViewDelegate, NSMenuItemValidation {
    let window: NSWindow
    let counterLabel = NSTextField(labelWithString: "counter=0")
    var counterValue = 0
    let textInput = NSTextField(string: "")
    let textInputMirror = NSTextField(labelWithString: "")
    let textInputCommit = NSTextField(labelWithString: "committed=none")
    let lastActionLabel = NSTextField(labelWithString: "last_action=none")
    let clickCountLabel = NSTextField(labelWithString: "clicks=0")
    var clicks = 0
    let sliderValueLabel = NSTextField(labelWithString: "slider_value=0")
    private var sliderStarts = 0
    private var sliderPeak = 0
    let checkStateLabel = NSTextField(labelWithString: "agreed=false")
    let actsThenErrors = RaisingCheckbox(checkboxWithTitle: "Acts then errors", target: nil, action: nil)
    let errorsOnly = RaisingCheckbox(checkboxWithTitle: "Errors only", target: nil, action: nil)
    let erroringTogglesLabel = NSTextField(labelWithString: "")
    let disabledCheckbox = NSButton(checkboxWithTitle: "Unavailable option", target: nil, action: nil)
    let disabledStateLabel = NSTextField(labelWithString: "")
    // Lazy: an ordinary launch never creates the opt-in active-only controls.
    lazy var activeOnlyButton = ActiveOnlyButton(title: "Active only", target: nil, action: nil)
    lazy var activeOnlyField = NSTextField(string: "")
    lazy var activeOnlyLabel = NSTextField(labelWithString: "active_only=none")
    lazy var activationsLabel = NSTextField(labelWithString: "activations=0")
    var activations = 0
    let selectionItems = ["alpha", "beta", "gamma"]
    let selectionTable = NSTableView()
    let selectionStateLabel = NSTextField(labelWithString: "selection=none")
    let rowHelpGroup = HelpfulGroupView()
    let rowHelpGroupStateLabel = NSTextField(labelWithString: "group_pressed=0")
    let helpOnlyGroup = HelpOnlyGroupView()
    let unlabeledActionGroup = UnlabeledActionGroupView()
    let unlabeledActionStateLabel = NSTextField(labelWithString: "unlabeled_custom=0")
    var unlabeledCustomActions = 0
    var rowHelpGroupPresses = 0
    var rowCustomActions = 0
    let menuActionLabel = NSTextField(labelWithString: "menu_action=none")
    let saveSheetLabel = NSTextField(labelWithString: "save_sheet=none")
    let teamPopup = NSPopUpButton(frame: .zero, pullsDown: false)
    var applications = 0
    let popupValueLabel = NSTextField(labelWithString: "popup_value=Choose a team")
    let scrollOffsetLabel = NSTextField(labelWithString: "scroll_offset=0")
    let accelCountLabel = NSTextField(labelWithString: "accel_fired=0")
    var accelCount = 0
    var inputMonitor: Any?
    // Opt-in jev-use task controls and their app-owned state file.
    let taskStatePath = ProcessInfo.processInfo.environment[kTaskStateEnv]
    let noteField = NSTextField(string: "")
    var agreed = false
    var size = "none"
    var savedNote: String?
    var taskStateSequence = 0
    let taskDensity = taskDensityFromEnvironment()
    var distractorActions = 0

    // Pinned content size — every launch MUST produce a byte-identical window
    // so screenshot dimensions (and the hardcoded pixel coords the harness tests
    // rely on) never drift.
    static let kContentSize = NSSize(width: 720, height: 860)

    /// The pinned size, widened by the distractor sidebar in density mode.
    static func contentSize(density: Int?) -> NSSize {
        guard density != nil else { return kContentSize }
        return NSSize(width: kContentSize.width + kDistractorPanelWidth, height: kContentSize.height)
    }

    override init() {
        let contentSize = HarnessWindowController.contentSize(density: taskDensityFromEnvironment())
        let rect = NSRect(origin: NSPoint(x: 100, y: 100), size: contentSize)
        // No `.resizable`: a resizable window can be left at a different size,
        // and macOS would persist/restore that drifted frame on the next launch.
        let mask: NSWindow.StyleMask = [.titled, .closable, .miniaturizable]
        window = NSWindow(contentRect: rect, styleMask: mask, backing: .buffered, defer: false)
        window.title = kWindowTitle
        window.setAccessibilityIdentifier(kWindowAID)
        window.isReleasedWhenClosed = false
        // Deterministic geometry across launches. macOS persists and restores a
        // window's frame by default (Cocoa state restoration + frame autosave),
        // so a window that was nudged/resized — or laid out a hair differently on
        // a prior run — reopens at a drifted height (observed 832 vs 858 pt),
        // shifting screenshot dimensions and breaking tests that assume fixed
        // pixel coords. Opt out of restoration entirely and re-pin the content
        // size on every launch so each run is identical.
        window.isRestorable = false
        window.setFrameAutosaveName("")
        window.setContentSize(contentSize)
        super.init()
        buildContent()
        writeTaskState()
    }

    func show() {
        window.makeKeyAndOrderFront(nil)
        window.center()
    }

    // MARK: - Layout

    private func buildContent() {
        let content = NSStackView()
        content.orientation = .vertical
        content.alignment = .leading
        content.spacing = 8
        content.edgeInsets = NSEdgeInsets(top: 12, left: 20, bottom: 12, right: 20)
        content.translatesAutoresizingMaskIntoConstraints = false

        // counter
        content.addArrangedSubview(sectionLabel("counter"))
        let counterRow = NSStackView()
        counterRow.orientation = .horizontal
        counterRow.spacing = 12
        let inc = NSButton(title: "Increment", target: self, action: #selector(onIncrement))
        inc.setAccessibilityIdentifier(kIncrementButtonAID)
        let reset = NSButton(title: "Reset", target: self, action: #selector(onReset))
        reset.setAccessibilityIdentifier(kResetButtonAID)
        counterLabel.setAccessibilityIdentifier(kCounterLabelAID)
        counterLabel.font = NSFont.monospacedSystemFont(ofSize: 18, weight: .semibold)
        counterRow.addArrangedSubview(inc)
        counterRow.addArrangedSubview(reset)
        counterRow.addArrangedSubview(counterLabel)
        content.addArrangedSubview(counterRow)

        // text_body
        content.addArrangedSubview(sectionLabel("text_body"))
        let body = NSTextField(labelWithString:
            "This is the body of the harness test app. Marker: \(kTextBodyMarker). " +
            "Used to verify get_window_state can extract known text.")
        body.setAccessibilityIdentifier(kTextBodyAID)
        body.maximumNumberOfLines = 3
        body.preferredMaxLayoutWidth = 600
        content.addArrangedSubview(body)

        // text_input
        content.addArrangedSubview(sectionLabel("text_input"))
        textInput.setAccessibilityIdentifier(kTextInputAID)
        textInput.placeholderString = "Type here…"
        textInput.delegate = self
        textInput.translatesAutoresizingMaskIntoConstraints = false
        textInputMirror.setAccessibilityIdentifier(kTextInputMirrorAID)
        textInputMirror.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        textInputCommit.setAccessibilityIdentifier(kTextInputCommitAID)
        textInputCommit.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        let inputRow = NSStackView()
        inputRow.orientation = .horizontal
        inputRow.spacing = 12
        inputRow.addArrangedSubview(textInput)
        inputRow.addArrangedSubview(textInputMirror)
        inputRow.addArrangedSubview(textInputCommit)
        NSLayoutConstraint.activate([
            textInput.widthAnchor.constraint(equalToConstant: 240),
        ])
        content.addArrangedSubview(inputRow)

        // click_target — a REAL NSButton so it is in the AX tree and addressable
        // by element_token (AppKit NSButton ignores synthetic pixel clicks, but
        // AXPress works). AXPress / single mouse → click; pixel double → double_click;
        // right-click → right_click. (matches WPF btn-clicktarget contract.)
        content.addArrangedSubview(sectionLabel("click_target"))
        let clickTarget = ClickTargetButton(title: "Click target (left / right / double)",
                                             target: self, action: #selector(onClickTarget))
        clickTarget.harness = self
        clickTarget.setAccessibilityIdentifier(kClickTargetAID)
        lastActionLabel.setAccessibilityIdentifier(kLastActionAID)
        lastActionLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        clickCountLabel.setAccessibilityIdentifier(kClickCountAID)
        clickCountLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        accelCountLabel.setAccessibilityIdentifier(kAccelCountAID)
        accelCountLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        let clickRow = NSStackView()
        clickRow.orientation = .horizontal
        clickRow.spacing = 12
        clickRow.addArrangedSubview(clickTarget)
        clickRow.addArrangedSubview(lastActionLabel)
        clickRow.addArrangedSubview(clickCountLabel)
        clickRow.addArrangedSubview(accelCountLabel)
        content.addArrangedSubview(clickRow)

        // slider — NSSlider drives the `drag` / `set_value` tools (AXValue).
        content.addArrangedSubview(sectionLabel("slider"))
        let slider = NSSlider(value: 0, minValue: 0, maxValue: 100,
                              target: self, action: #selector(onSlider))
        installInputMonitor(slider: slider)
        slider.setAccessibilityIdentifier(kSliderAID)
        slider.isContinuous = true
        slider.translatesAutoresizingMaskIntoConstraints = false
        sliderValueLabel.setAccessibilityIdentifier(kSliderValueAID)
        sliderValueLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        let sliderRow = NSStackView()
        sliderRow.orientation = .horizontal
        sliderRow.spacing = 12
        sliderRow.addArrangedSubview(slider)
        sliderRow.addArrangedSubview(sliderValueLabel)
        NSLayoutConstraint.activate([slider.widthAnchor.constraint(equalToConstant: 320)])
        content.addArrangedSubview(sliderRow)

        // checkable_controls — NSButton checkbox toggles AXValue.
        content.addArrangedSubview(sectionLabel("checkable_controls"))
        let checkbox = NSButton(checkboxWithTitle: "I agree",
                                target: self, action: #selector(onCheckbox(_:)))
        checkbox.setAccessibilityIdentifier(kCheckboxAID)
        checkbox.state = .off
        checkStateLabel.setAccessibilityIdentifier(kCheckStateAID)
        checkStateLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        let checkRow = NSStackView()
        checkRow.orientation = .horizontal
        checkRow.spacing = 12
        checkRow.addArrangedSubview(checkbox)
        checkRow.addArrangedSubview(checkStateLabel)
        selectionTable.headerView = nil
        selectionTable.allowsMultipleSelection = true
        selectionTable.dataSource = self
        selectionTable.delegate = self
        let selectionColumn = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("selection-column"))
        selectionColumn.width = 140
        selectionTable.addTableColumn(selectionColumn)
        let selectionScroll = NSScrollView()
        selectionScroll.documentView = selectionTable
        selectionScroll.hasVerticalScroller = true
        selectionScroll.borderType = .lineBorder
        selectionScroll.translatesAutoresizingMaskIntoConstraints = false
        selectionStateLabel.setAccessibilityIdentifier(kSelectionStateAID)
        selectionStateLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        checkRow.addArrangedSubview(selectionScroll)
        checkRow.addArrangedSubview(selectionStateLabel)
        NSLayoutConstraint.activate([
            selectionScroll.widthAnchor.constraint(equalToConstant: 150),
            selectionScroll.heightAnchor.constraint(equalToConstant: 68),
        ])
        content.addArrangedSubview(checkRow)

        content.addArrangedSubview(sectionLabel("group_with_help"))
        rowHelpGroup.setAccessibilityIdentifier(kRowHelpGroupAID)
        rowHelpGroup.translatesAutoresizingMaskIntoConstraints = false
        rowHelpGroup.onPress = { [weak self] in self?.onRowHelpGroupPress() }
        rowHelpGroup.onCustomAction = { [weak self] in
            guard let self else { return }
            self.rowCustomActions += 1
            self.rowHelpGroupStateLabel.stringValue = "group_custom=\(self.rowCustomActions)"
        }
        rowHelpGroupStateLabel.setAccessibilityIdentifier(kRowHelpGroupStateAID)
        rowHelpGroupStateLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        let groupRow = NSStackView()
        groupRow.orientation = .horizontal
        groupRow.spacing = 12
        groupRow.addArrangedSubview(rowHelpGroup)
        groupRow.addArrangedSubview(rowHelpGroupStateLabel)
        helpOnlyGroup.translatesAutoresizingMaskIntoConstraints = false
        groupRow.addArrangedSubview(helpOnlyGroup)
        NSLayoutConstraint.activate([
            rowHelpGroup.widthAnchor.constraint(equalToConstant: 60),
            rowHelpGroup.heightAnchor.constraint(equalToConstant: 28),
            helpOnlyGroup.widthAnchor.constraint(equalToConstant: 28),
            helpOnlyGroup.heightAnchor.constraint(equalToConstant: 28),
        ])
        content.addArrangedSubview(groupRow)

        unlabeledActionGroup.setAccessibilityIdentifier(kUnlabeledActionGroupAID)
        unlabeledActionGroup.translatesAutoresizingMaskIntoConstraints = false
        unlabeledActionGroup.onCustomAction = { [weak self] in
            guard let self else { return }
            self.unlabeledCustomActions += 1
            self.unlabeledActionStateLabel.stringValue = "unlabeled_custom=\(self.unlabeledCustomActions)"
        }
        unlabeledActionStateLabel.setAccessibilityIdentifier(kUnlabeledActionStateAID)
        unlabeledActionStateLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        let unlabeledRow = NSStackView()
        unlabeledRow.orientation = .horizontal
        unlabeledRow.spacing = 12
        unlabeledRow.addArrangedSubview(unlabeledActionGroup)
        unlabeledRow.addArrangedSubview(unlabeledActionStateLabel)
        NSLayoutConstraint.activate([
            unlabeledActionGroup.widthAnchor.constraint(equalToConstant: 28),
            unlabeledActionGroup.heightAnchor.constraint(equalToConstant: 28),
        ])
        content.addArrangedSubview(unlabeledRow)

        // context_menu — NSButton with an attached NSMenu. Right-click opens the
        // native contextual menu; selecting an item updates menu_action=.
        content.addArrangedSubview(sectionLabel("context_menu"))
        let contextButton = NSButton(title: "Right-click for context menu",
                                     target: nil, action: nil)
        contextButton.setAccessibilityIdentifier(kContextButtonAID)
        let ctxMenu = NSMenu()
        for title in ["Cut", "Copy", "Paste"] {
            let item = NSMenuItem(title: title, action: #selector(onContextItem(_:)), keyEquivalent: "")
            item.target = self
            item.setAccessibilityIdentifier("ctx-\(title.lowercased())")
            ctxMenu.addItem(item)
        }
        contextButton.menu = ctxMenu
        menuActionLabel.setAccessibilityIdentifier(kMenuActionAID)
        menuActionLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        let contextRow = NSStackView()
        contextRow.orientation = .horizontal
        contextRow.spacing = 12
        contextRow.addArrangedSubview(contextButton)
        contextRow.addArrangedSubview(menuActionLabel)
        content.addArrangedSubview(contextRow)

        // popup_select — an NSPopUpButton whose menu is opened by AXPress.
        // Background tests check the user's front window keeps key status
        // while the menu is open.
        content.addArrangedSubview(sectionLabel("popup_select"))
        let withApply = ProcessInfo.processInfo.environment["CUA_APPKIT_POPUP_APPLY"] == "1"
        teamPopup.addItems(withTitles: withApply
            ? ["Low", "Medium", "High"]
            : ["Choose a team", "Design", "Research", "Finance"])
        teamPopup.target = self
        teamPopup.action = #selector(onTeamPopup(_:))
        teamPopup.setAccessibilityIdentifier(kPopupAID)
        teamPopup.setAccessibilityLabel(withApply ? "Priority" : "Team")
        popupValueLabel.setAccessibilityIdentifier(kPopupValueAID)
        popupValueLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        let popupRow = NSStackView()
        popupRow.orientation = .horizontal
        popupRow.spacing = 12
        popupRow.addArrangedSubview(teamPopup)
        if withApply {
            popupValueLabel.stringValue = "popup_value=Low"
            let apply = NSButton(title: "Apply", target: self, action: #selector(onApplyPopup))
            apply.setAccessibilityIdentifier("btn-apply-popup")
            popupRow.addArrangedSubview(apply)
        }
        popupRow.addArrangedSubview(popupValueLabel)
        content.addArrangedSubview(popupRow)

        // scroll_target
        content.addArrangedSubview(sectionLabel("scroll_target"))
        let scrollWrap = NSStackView()
        scrollWrap.orientation = .horizontal
        scrollWrap.spacing = 12
        let scroller = NSScrollView(frame: NSRect(x: 0, y: 0, width: 480, height: 120))
        scroller.translatesAutoresizingMaskIntoConstraints = false
        scroller.hasVerticalScroller = true
        scroller.borderType = .lineBorder
        let bodyText = NSTextView(frame: NSRect(x: 0, y: 0, width: 460, height: 600))
        bodyText.isEditable = false
        // The NSScrollView's AXScrollArea is NOT surfaced by get_window_state — only
        // the document AXTextArea is. Put scroll-tall on the document view so the
        // scroller_aid contract resolves to the actual scrollable AX node.
        bodyText.setAccessibilityIdentifier(kScrollerAID)
        // Keep this small (one AX node per line on macOS) so the get_window_state
        // tree walk doesn't exhaust its element budget before reaching the rest
        // of the scenarios. 30 lines is plenty for verifying scroll offset.
        var bigBody = kScrollTopMarker + "\n"
        for i in 0..<30 {
            bigBody += "Line \(i)\n"
        }
        bigBody += kScrollBottomMarker
        bodyText.string = bigBody
        scroller.documentView = bodyText
        scrollOffsetLabel.setAccessibilityIdentifier(kScrollOffsetAID)
        scrollOffsetLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        NotificationCenter.default.addObserver(
            self, selector: #selector(onScroll),
            name: NSView.boundsDidChangeNotification,
            object: scroller.contentView)
        scroller.contentView.postsBoundsChangedNotifications = true
        scrollWrap.addArrangedSubview(scroller)
        scrollWrap.addArrangedSubview(scrollOffsetLabel)
        NSLayoutConstraint.activate([
            scroller.widthAnchor.constraint(equalToConstant: 480),
            scroller.heightAnchor.constraint(equalToConstant: 120),
        ])
        content.addArrangedSubview(scrollWrap)

        // exit
        let exit = NSButton(title: "Exit", target: self, action: #selector(onExit))
        exit.setAccessibilityIdentifier(kExitButtonAID)
        content.addArrangedSubview(exit)

        if taskStatePath != nil {
            addTaskControls(to: content)
        }
        if ProcessInfo.processInfo.environment[kErroringTogglesEnv] == "1" {
            addErroringToggles(to: content)
        }
        if ProcessInfo.processInfo.environment[kDisabledControlEnv] == "1" {
            addDisabledControl(to: content)
        }
        if ProcessInfo.processInfo.environment[kSaveSheetEnv] == "1" {
            addSaveSheetControls(to: content)
        }

        // No outer scroll-view wrap: the content is sized to fit the window
        // so the only scrollable surface is the inner scroll_target NSScrollView.
        // Otherwise scroll events delivered at window-local coords get
        // consumed by the outer scroll view before reaching the inner one,
        // and `scroll` tool tests can't deterministically move the inner offset.
        let container = NSView(frame: window.contentLayoutRect)
        container.autoresizingMask = [.width, .height]
        content.translatesAutoresizingMaskIntoConstraints = false
        var contentLeading: CGFloat = 0
        if let density = taskDensity {
            // Added first, so the sidebar precedes the content in depth-first
            // order, as a sidebar does in a typical document app.
            let panel = distractorPanel(density)
            container.addSubview(panel)
            NSLayoutConstraint.activate([
                panel.topAnchor.constraint(equalTo: container.topAnchor, constant: 12),
                panel.leadingAnchor.constraint(equalTo: container.leadingAnchor, constant: 16),
                panel.widthAnchor.constraint(equalToConstant: kDistractorPanelWidth - 24),
            ])
            contentLeading = kDistractorPanelWidth
        }
        container.addSubview(content)
        NSLayoutConstraint.activate([
            content.topAnchor.constraint(equalTo: container.topAnchor),
            content.leadingAnchor.constraint(equalTo: container.leadingAnchor, constant: contentLeading),
            content.trailingAnchor.constraint(equalTo: container.trailingAnchor),
            content.widthAnchor.constraint(equalToConstant: 700),
        ])
        window.contentView = container
    }

    /// Opt-in controls for the jev-use native tasks. They are appended below
    /// Exit, inside the pinned window's spare height, so every control above
    /// keeps its ordinary position and AX identity.
    private func addTaskControls(to content: NSStackView) {
        content.addArrangedSubview(sectionLabel("jev_use_tasks"))
        noteField.setAccessibilityIdentifier(kNoteFieldAID)
        // An accessibility label and no placeholder: macOS reports an empty
        // field's placeholder as its value, which jev-use treats as unlabeled.
        noteField.setAccessibilityLabel("Note")
        noteField.translatesAutoresizingMaskIntoConstraints = false
        let save = NSButton(title: "Save note", target: self, action: #selector(onSaveNote))
        save.setAccessibilityIdentifier(kSaveNoteButtonAID)
        let noteRow = NSStackView()
        noteRow.orientation = .horizontal
        noteRow.spacing = 12
        noteRow.addArrangedSubview(noteField)
        noteRow.addArrangedSubview(save)
        NSLayoutConstraint.activate([noteField.widthAnchor.constraint(equalToConstant: 240)])
        content.addArrangedSubview(noteRow)

        let sizeRow = NSStackView()
        sizeRow.orientation = .horizontal
        sizeRow.spacing = 12
        for title in kSizeOptions {
            // Radio buttons that share a superview and an action form one group.
            let radio = NSButton(radioButtonWithTitle: title, target: self,
                                 action: #selector(onSize(_:)))
            radio.setAccessibilityIdentifier("rad-size-\(title.lowercased())")
            radio.state = .off
            sizeRow.addArrangedSubview(radio)
        }
        content.addArrangedSubview(sizeRow)
    }

    /// Opt-in erroring toggles (#3835), appended below Exit like the task
    /// controls so every ordinary control keeps its position. The label is the
    /// fixture's own record of both states.
    private func addErroringToggles(to content: NSStackView) {
        content.addArrangedSubview(sectionLabel("erroring_toggles"))
        actsThenErrors.setAccessibilityIdentifier(kActsThenErrorsAID)
        actsThenErrors.toggles = true
        errorsOnly.setAccessibilityIdentifier(kErrorsOnlyAID)
        erroringTogglesLabel.setAccessibilityIdentifier(kErroringTogglesStateAID)
        erroringTogglesLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        let row = NSStackView()
        row.orientation = .horizontal
        row.spacing = 12
        for box in [actsThenErrors, errorsOnly] {
            box.state = .off
            box.onChange = { [weak self] in self?.recordErroringToggles() }
            row.addArrangedSubview(box)
        }
        row.addArrangedSubview(erroringTogglesLabel)
        content.addArrangedSubview(row)
        recordErroringToggles()
    }

    private func recordErroringToggles() {
        erroringTogglesLabel.stringValue =
            "acts_then_errors=\(actsThenErrors.state == .on) errors_only=\(errorsOnly.state == .on)"
    }

    /// Opt-in disabled checkbox (#3949), appended below Exit like the other
    /// opt-in controls. The label records the box's state, which must never
    /// change: a disabled control reads as present but cannot be pressed.
    private func addDisabledControl(to content: NSStackView) {
        content.addArrangedSubview(sectionLabel("disabled_control"))
        disabledCheckbox.setAccessibilityIdentifier(kDisabledCheckboxAID)
        disabledCheckbox.state = .off
        disabledCheckbox.target = self
        disabledCheckbox.action = #selector(onDisabledCheckbox)
        disabledCheckbox.isEnabled = false
        disabledStateLabel.setAccessibilityIdentifier(kDisabledStateAID)
        disabledStateLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        let row = NSStackView()
        row.orientation = .horizontal
        row.spacing = 12
        row.addArrangedSubview(disabledCheckbox)
        row.addArrangedSubview(disabledStateLabel)
        content.addArrangedSubview(row)
        onDisabledCheckbox()

        // Enabled only while the app is active, like a toolbar item in a
        // window that is not key: activation is what makes them usable.
        activeOnlyButton.setAccessibilityIdentifier(kActiveOnlyButtonAID)
        activeOnlyButton.target = self
        activeOnlyButton.action = #selector(onActiveOnlyPress)
        activeOnlyButton.onEvent = { [weak self] in self?.recordActiveOnly($0) }
        activeOnlyField.setAccessibilityIdentifier(kActiveOnlyFieldAID)
        activeOnlyField.delegate = self
        activeOnlyLabel.setAccessibilityIdentifier(kActiveOnlyStateAID)
        activeOnlyLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        let activeRow = NSStackView()
        activeRow.orientation = .horizontal
        activeRow.spacing = 12
        activeRow.addArrangedSubview(activeOnlyButton)
        activeRow.addArrangedSubview(activeOnlyField)
        activeRow.addArrangedSubview(activeOnlyLabel)
        activationsLabel.setAccessibilityIdentifier(kActivationsAID)
        activationsLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        activeRow.addArrangedSubview(activationsLabel)
        NSLayoutConstraint.activate([activeOnlyField.widthAnchor.constraint(equalToConstant: 160)])
        content.addArrangedSubview(activeRow)
        for name in [NSApplication.didBecomeActiveNotification,
                     NSApplication.didResignActiveNotification] {
            NotificationCenter.default.addObserver(
                self, selector: #selector(syncActiveOnly(_:)), name: name, object: nil)
        }
        syncActiveOnly(nil)
    }

    @objc private func onDisabledCheckbox() {
        disabledStateLabel.stringValue = "disabled_checked=\(disabledCheckbox.state == .on)"
    }

    /// Also counts activations, so a refused call can show it activated the
    /// app before refusing rather than refusing up front.
    @objc private func syncActiveOnly(_ note: Notification?) {
        activeOnlyButton.isEnabled = NSApp.isActive
        activeOnlyField.isEnabled = NSApp.isActive
        if note?.name == NSApplication.didBecomeActiveNotification {
            activations += 1
            activationsLabel.stringValue = "activations=\(activations)"
        }
    }

    @objc private func onActiveOnlyPress() { recordActiveOnly("click") }

    private func recordActiveOnly(_ event: String) {
        activeOnlyLabel.stringValue = "active_only=\(event)"
    }

    /// Opt-in Save sheet (#3351, #4392), appended below Exit like the task
    /// controls so every ordinary control keeps its position. The panel's
    /// controls live in the main window's accessibility tree while it is open;
    /// the label is the fixture's own record of how the panel ended.
    private func addSaveSheetControls(to content: NSStackView) {
        content.addArrangedSubview(sectionLabel("save_sheet"))
        let open = NSButton(title: "Save…", target: self, action: #selector(onSaveSheet))
        open.setAccessibilityIdentifier(kSaveSheetButtonAID)
        saveSheetLabel.setAccessibilityIdentifier(kSaveSheetStateAID)
        saveSheetLabel.font = NSFont.monospacedSystemFont(ofSize: 14, weight: .regular)
        let row = NSStackView(views: [open, saveSheetLabel])
        row.orientation = .horizontal
        row.spacing = 12
        content.addArrangedSubview(row)
    }

    @objc private func saveSheetBecameKey(_ notification: Notification) {
        saveSheetLabel.stringValue = "save_sheet=key"
    }

    @objc private func onSaveSheet() {
        let panel = NSSavePanel()
        panel.directoryURL = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
        panel.nameFieldStringValue = kSaveSheetDefaultName
        saveSheetLabel.stringValue = "save_sheet=open"
        NotificationCenter.default.addObserver(
            self, selector: #selector(saveSheetBecameKey(_:)),
            name: NSWindow.didBecomeKeyNotification, object: panel)
        panel.beginSheetModal(for: window) { [weak self] response in
            guard let self else { return }
            NotificationCenter.default.removeObserver(
                self, name: NSWindow.didBecomeKeyNotification, object: panel)
            let name = panel.url?.lastPathComponent ?? ""
            self.saveSheetLabel.stringValue =
                response == .OK ? "save_sheet=saved name=\(name)" : "save_sheet=cancelled"
        }
    }

    /// Benign distractor controls for density mode (#4312): a grid of buttons,
    /// labeled text fields, checkboxes, and radio groups. Each radio row is
    /// its own group (radio buttons group by superview and action).
    private func distractorPanel(_ density: Int) -> NSStackView {
        let (buttons, checkboxes, groups, fields) = kDensityCounts[density]!
        let panel = NSStackView()
        panel.orientation = .vertical
        panel.alignment = .leading
        panel.spacing = 8
        panel.translatesAutoresizingMaskIntoConstraints = false
        panel.addArrangedSubview(sectionLabel("jev_use_distractors"))
        func row() -> NSStackView {
            let row = NSStackView()
            row.orientation = .horizontal
            row.spacing = 8
            return row
        }
        let buttonTitles = Array(kDistractorButtons.prefix(buttons))
        for start in stride(from: 0, to: buttonTitles.count, by: 4) {
            let buttonRow = row()
            for title in buttonTitles[start..<min(start + 4, buttonTitles.count)] {
                buttonRow.addArrangedSubview(
                    NSButton(title: title, target: self, action: #selector(onDistractor(_:))))
            }
            panel.addArrangedSubview(buttonRow)
        }
        let fieldRow = row()
        for title in kDistractorFields.prefix(fields) {
            // An accessibility label and no placeholder, like the Note field.
            let field = NSTextField(string: "")
            field.setAccessibilityLabel(title)
            field.target = self
            field.action = #selector(onDistractor(_:))
            field.translatesAutoresizingMaskIntoConstraints = false
            NSLayoutConstraint.activate([field.widthAnchor.constraint(equalToConstant: 200)])
            fieldRow.addArrangedSubview(field)
        }
        panel.addArrangedSubview(fieldRow)
        let checkTitles = Array(kDistractorCheckboxes.prefix(checkboxes))
        for start in stride(from: 0, to: checkTitles.count, by: 3) {
            let checkRow = row()
            for title in checkTitles[start..<min(start + 3, checkTitles.count)] {
                checkRow.addArrangedSubview(
                    NSButton(checkboxWithTitle: title, target: self, action: #selector(onDistractor(_:))))
            }
            panel.addArrangedSubview(checkRow)
        }
        for options in kDistractorRadioGroups.prefix(groups) {
            let radioRow = row()
            for title in options {
                let radio = NSButton(radioButtonWithTitle: title, target: self,
                                     action: #selector(onDistractor(_:)))
                radio.state = .off
                radioRow.addArrangedSubview(radio)
            }
            panel.addArrangedSubview(radioRow)
        }
        return panel
    }

    @objc private func onDistractor(_ sender: Any) {
        distractorActions += 1
        writeTaskState()
    }

    /// Atomically rewrite the app-owned task state. The jev-use task oracle
    /// reads this file; it never depends on Cua Driver's own observations.
    private func writeTaskState() {
        guard let path = taskStatePath else { return }
        taskStateSequence += 1
        var state: [String: Any] = [
            "schema": kTaskStateSchema,
            "pid": Int(ProcessInfo.processInfo.processIdentifier),
            "seq": taskStateSequence,
            "counter": counterValue,
            "agreed": agreed,
            "size": size,
            "note_saved": savedNote.map { $0 as Any } ?? NSNull(),
        ]
        if let density = taskDensity {
            state["density"] = density
            state["distractor_actions"] = distractorActions
        }
        do {
            let data = try JSONSerialization.data(withJSONObject: state, options: [.sortedKeys])
            try data.write(to: URL(fileURLWithPath: path), options: .atomic)
        } catch {
            fputs("failed to write task state: \(error)\n", stderr)
        }
    }

    private func sectionLabel(_ id: String) -> NSTextField {
        let f = NSTextField(labelWithString: "▸ \(id)")
        f.font = NSFont.systemFont(ofSize: 13, weight: .bold)
        f.textColor = .secondaryLabelColor
        return f
    }

    private func installInputMonitor(slider: NSSlider) {
        inputMonitor = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .leftMouseDown]) {
            [weak self] event in
            guard let self else { return event }
            if event.type == .leftMouseDown {
                if event.window === self.window,
                   slider.bounds.contains(slider.convert(event.locationInWindow, from: nil)) {
                    self.sliderStarts += 1
                }
                return event
            }
            let flags = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
            let chordFlags: NSEvent.ModifierFlags = [.control, .shift]
            let key = event.charactersIgnoringModifiers?.lowercased()
            let isChord = flags.contains(chordFlags) && key == "k"
            let hasModifiers = !flags.intersection([.command, .control, .option, .shift]).isEmpty
            let isPlainF5 = event.keyCode == 96 && !hasModifiers
            if isChord || isPlainF5 {
                self.accelCount += 1
                self.accelCountLabel.stringValue = "accel_fired=\(self.accelCount)"
                return nil
            }
            return event
        }
    }

    deinit {
        if let inputMonitor {
            NSEvent.removeMonitor(inputMonitor)
        }
    }

    // MARK: - Actions

    @objc private func onIncrement() {
        counterValue += 1
        counterLabel.stringValue = "counter=\(counterValue)"
        writeTaskState()
    }

    @objc private func onReset() {
        counterValue = 0
        counterLabel.stringValue = "counter=0"
        writeTaskState()
    }

    private func onRowHelpGroupPress() {
        rowHelpGroupPresses += 1
        rowHelpGroupStateLabel.stringValue = "group_pressed=\(rowHelpGroupPresses)"
    }

    @objc private func onExit() {
        NSApp.terminate(nil)
    }

    @objc private func onScroll(_ note: Notification) {
        guard let clip = note.object as? NSClipView else { return }
        scrollOffsetLabel.stringValue = "scroll_offset=\(Int(clip.documentVisibleRect.origin.y))"
    }

    @objc private func onSlider(_ sender: NSSlider) {
        let value = Int(sender.doubleValue.rounded())
        sliderPeak = max(sliderPeak, value)
        sliderValueLabel.stringValue = "slider_value=\(value) peak=\(sliderPeak) starts=\(sliderStarts)"
    }

    @objc private func onCheckbox(_ sender: NSButton) {
        checkStateLabel.stringValue = "agreed=\(sender.state == .on)"
        agreed = sender.state == .on
        writeTaskState()
    }

    @objc private func onSaveNote() {
        savedNote = noteField.stringValue
        writeTaskState()
    }

    @objc private func onSize(_ sender: NSButton) {
        size = sender.title.lowercased()
        writeTaskState()
    }

    func numberOfRows(in tableView: NSTableView) -> Int {
        selectionItems.count
    }

    func tableView(_ tableView: NSTableView,
                   viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        let value = selectionItems[row]
        let field = NSTextField(labelWithString: value)
        field.isSelectable = true
        field.setAccessibilityIdentifier("selection-\(value)")
        return field
    }

    func tableViewSelectionDidChange(_ notification: Notification) {
        let values = selectionTable.selectedRowIndexes.map { selectionItems[$0] }
        selectionStateLabel.stringValue = values.isEmpty
            ? "selection=none"
            : "selection=\(values.joined(separator: ","))"
    }

    @objc private func onContextItem(_ sender: NSMenuItem) {
        menuActionLabel.stringValue = "menu_action=\(sender.title)"
    }

    @objc private func onTeamPopup(_ sender: NSPopUpButton) {
        popupValueLabel.stringValue = "popup_value=\(sender.titleOfSelectedItem ?? "")"
    }

    @objc private func onApplyPopup() {
        applications += 1
        popupValueLabel.stringValue = "applied_\(applications)=\(teamPopup.titleOfSelectedItem ?? "")"
        // Each trial starts at Low. Programmatic selection sends no button action.
        teamPopup.selectItem(at: 0)
    }

    @objc func onArrangeLeft(_ sender: NSMenuItem) {
        menuActionLabel.stringValue = "menu_action=window_arrange_left"
    }

    @objc func onRecordCommand(_ sender: NSMenuItem) {
        menuActionLabel.stringValue = "menu_action=window_record_command"
    }

    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        if menuItem.action == #selector(onArrangeLeft(_:)) {
            // Real macOS Window-menu commands are contextual: the application
            // being active is insufficient when the requested window is not
            // key. Keep this fixture honest so invoke_menu must establish the
            // exact window context before resolving the final item.
            return NSApp.isActive && window.isKeyWindow
        }
        return true
    }

    func controlTextDidChange(_ obj: Notification) {
        guard let field = obj.object as? NSTextField else { return }
        if field === textInput {
            textInputMirror.stringValue = field.stringValue
        } else if field.accessibilityIdentifier() == kActiveOnlyFieldAID {
            recordActiveOnly("text:\(field.stringValue)")
        }
    }

    func controlTextDidEndEditing(_ obj: Notification) {
        guard let field = obj.object as? NSTextField else { return }
        if field === textInput {
            textInputCommit.stringValue = "committed=\(field.stringValue)"
            runControlledCommand(field.stringValue)
        }
    }

    /// Test-only terminal-like command seam. It accepts exactly one harmless
    /// synthetic command and has a child process create the external oracle;
    /// arbitrary field contents are never executed.
    private func runControlledCommand(_ command: String) {
        guard command == "printf cua-press-key",
              let oraclePath = ProcessInfo.processInfo.environment["CUA_APPKIT_COMMAND_ORACLE"]
        else { return }

        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/bin/sh")
        process.arguments = [
            "-c",
            "printf cua-press-key > \"$1\"",
            "cua-appkit-command",
            oraclePath,
        ]
        do {
            try process.run()
        } catch {
            textInputCommit.stringValue = "command_error=launch_failed"
        }
    }

    // Click target — single source of truth for all three actions.
    @objc func onClickTarget() { recordClick("click") }
    func clickTargetSawDouble() { recordClick("double_click") }
    func clickTargetSawRight() { recordClick("right_click") }
    private func recordClick(_ action: String) {
        clicks += 1
        lastActionLabel.stringValue = "last_action=\(action)"
        clickCountLabel.stringValue = "clicks=\(clicks)"
    }
}

// MARK: - Click target button

// A real NSButton (so it shows up in the AX tree and is element_token-addressable
// via AXPress) that additionally reports double-click and right-click. AXPress and
// single mouse-up fire the target/action (→ click); a pixel double-click is caught
// here before super so it reports double_click; right-click reports right_click.
/// A checkbox whose accessibility press raises after optionally toggling.
/// AppKit answers that AXPress with an AX error, as Finder's toolbar view
/// switcher does after it has switched the view (#3835).
final class RaisingCheckbox: NSButton {
    var toggles = false
    var onChange: (() -> Void)?

    override func accessibilityPerformPress() -> Bool {
        if toggles {
            state = state == .on ? .off : .on
            onChange?()
        }
        NSException(name: .genericException, reason: "harness press handler raised",
                    userInfo: nil).raise()
        return false
    }
}

final class ClickTargetButton: NSButton {
    weak var harness: HarnessWindowController?

    override func mouseDown(with event: NSEvent) {
        if event.clickCount == 2 {
            harness?.clickTargetSawDouble()
            return
        }
        super.mouseDown(with: event)
    }
    override func rightMouseDown(with event: NSEvent) {
        harness?.clickTargetSawRight()
    }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
}

/// The active-only button: AXPress and a single click fire its action; a
/// pixel double-click reports itself before AppKit's tracking loop, and a
/// middle click reports itself.
final class ActiveOnlyButton: NSButton {
    var onEvent: ((String) -> Void)?

    override func mouseDown(with event: NSEvent) {
        if event.clickCount == 2 && isEnabled {
            onEvent?("double_click")
            return
        }
        super.mouseDown(with: event)
    }
    override func otherMouseDown(with event: NSEvent) {
        if isEnabled { onEvent?("middle_click") }
    }
}

// Opt-in windows for the persistent exact-window activation certification.
// Ordinary harness launches remain byte-for-byte and behaviorally unchanged.
final class BringToFrontMatrixWindows {
    let secondary: NSWindow
    var sheet: NSWindow?
    var floating: NSPanel?

    init(parent: NSWindow, mode: String) {
        secondary = NSWindow(
            contentRect: NSRect(x: 40, y: 40, width: 420, height: 240),
            styleMask: [.titled, .closable], backing: .buffered, defer: false)
        secondary.title = kSecondaryWindowTitle
        secondary.isReleasedWhenClosed = false
        secondary.isRestorable = false
        secondary.contentView = NSTextField(labelWithString: "bring_to_front secondary ordinary window")
        secondary.orderFront(nil)

        if mode == "sheet" || mode == "sheet-input" {
            let candidate = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 360, height: 160),
                styleMask: [.titled], backing: .buffered, defer: false)
            candidate.title = kSheetWindowTitle
            candidate.contentView = NSTextField(labelWithString: "modal sheet blocks parent key status")
            // An editable field, like Finder's Go to Folder path, for keys
            // addressed to the sheet or to its parent window.
            var field: NSTextField?
            if mode == "sheet-input" {
                let input = NSTextField(frame: NSRect(x: 20, y: 60, width: 320, height: 24))
                input.setAccessibilityIdentifier(kSheetInputAID)
                let content = NSView(frame: NSRect(x: 0, y: 0, width: 360, height: 160))
                content.addSubview(input)
                candidate.contentView = content
                field = input
            }
            sheet = candidate
            parent.beginSheet(candidate)
            if let field {
                candidate.makeFirstResponder(field)
            }
        } else if mode == "open-panel" {
            // A native Open panel attached as a sheet, browsing a folder with
            // enough files that its file browser alone outgrows a default
            // read (issue #3351).
            let panel = NSOpenPanel()
            panel.canChooseDirectories = true
            if let directory = ProcessInfo.processInfo.environment["CUA_HARNESS_OPEN_PANEL_DIR"] {
                panel.directoryURL = URL(fileURLWithPath: directory)
            }
            sheet = panel
            panel.beginSheetModal(for: parent) { _ in }
        } else if mode == "floating" {
            let candidate = NSPanel(
                contentRect: NSRect(x: 180, y: 180, width: 320, height: 140),
                styleMask: [.titled, .utilityWindow], backing: .buffered, defer: false)
            candidate.title = kFloatingWindowTitle
            candidate.level = .floating
            candidate.isFloatingPanel = true
            candidate.contentView = NSTextField(labelWithString: "floating accessory panel")
            candidate.orderFront(nil)
            floating = candidate
        }
    }
}

func writeBringToFrontWindowReport(
    main: NSWindow,
    matrix: BringToFrontMatrixWindows?
) {
    guard let path = ProcessInfo.processInfo.environment["CUA_HARNESS_WINDOW_REPORT"] else {
        return
    }
    var lines = ["main=\(main.windowNumber)"]
    if let matrix {
        lines.append("secondary=\(matrix.secondary.windowNumber)")
        if let sheet = matrix.sheet {
            lines.append("sheet=\(sheet.windowNumber)")
        }
        if let floating = matrix.floating {
            lines.append("floating=\(floating.windowNumber)")
        }
    }
    do {
        try (lines.joined(separator: "\n") + "\n").write(
            toFile: path, atomically: true, encoding: .utf8)
    } catch {
        fputs("failed to write window report: \(error)\n", stderr)
    }
}

// MARK: - Menu bar (Mac-specific scenario: ns_menubar)

func installMenuBar(target: HarnessWindowController) {
    let main = NSMenu()
    let appItem = NSMenuItem()
    main.addItem(appItem)
    let appMenu = NSMenu(title: "App")
    let testItem = NSMenuItem(title: kMenuItemTitle, action: nil, keyEquivalent: "")
    testItem.setAccessibilityIdentifier("menu-test-item")
    appMenu.addItem(testItem)
    appMenu.addItem(NSMenuItem.separator())
    appMenu.addItem(NSMenuItem(title: "Quit",
                               action: #selector(NSApplication.terminate(_:)),
                               keyEquivalent: "q"))
    appItem.submenu = appMenu

    let windowItem = NSMenuItem(title: "Window", action: nil, keyEquivalent: "")
    let windowMenu = NSMenu(title: "Window")
    let arrangeItem = NSMenuItem(title: "Arrange", action: nil, keyEquivalent: "")
    let arrangeMenu = NSMenu(title: "Arrange")
    let leftItem = NSMenuItem(
        title: "Left",
        action: #selector(HarnessWindowController.onArrangeLeft(_:)),
        keyEquivalent: ""
    )
    leftItem.target = target
    leftItem.setAccessibilityIdentifier("menu-window-arrange-left")
    arrangeMenu.addItem(leftItem)
    arrangeItem.submenu = arrangeMenu
    windowMenu.addItem(arrangeItem)
    if ProcessInfo.processInfo.environment[kSaveSheetEnv] == "1" {
        let recordItem = NSMenuItem(
            title: "Record Command",
            action: #selector(HarnessWindowController.onRecordCommand(_:)),
            keyEquivalent: "j"
        )
        recordItem.keyEquivalentModifierMask = [.command, .control]
        recordItem.target = target
        windowMenu.addItem(recordItem)
    }
    windowItem.submenu = windowMenu
    main.addItem(windowItem)
    NSApp.mainMenu = main
    NSApp.windowsMenu = windowMenu
}

// MARK: - Entry

final class SingleClickReceiver: NSView {
    let journal: URL

    init(frame: NSRect, journal: URL) {
        self.journal = journal
        super.init(frame: frame)
        wantsLayer = true
        layer?.backgroundColor = NSColor.systemGreen.cgColor
        // Pointer movement reaches the view only through a tracking area, the
        // way a hover-gated control learns that the pointer arrived.
        addTrackingArea(NSTrackingArea(
            rect: .zero,
            options: [.mouseMoved, .activeAlways, .inVisibleRect],
            owner: self,
            userInfo: nil
        ))
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) is unsupported") }

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    func append(_ value: [String: Any]) {
        var data = try! JSONSerialization.data(withJSONObject: value, options: [.sortedKeys])
        data.append(0x0a)
        let file = try! FileHandle(forWritingTo: journal)
        defer { try! file.close() }
        try! file.seekToEnd()
        try! file.write(contentsOf: data)
    }

    func record(_ kind: String, _ event: NSEvent) {
        guard let window else { fatalError("receiver has no window") }
        var entry: [String: Any] = [
            "kind": kind,
            "timestamp": event.timestamp,
            "window_id": event.windowNumber,
            "x": event.locationInWindow.x,
            "y": window.frame.height - event.locationInWindow.y
        ]
        // clickCount raises for events that are not button presses.
        if event.type != .mouseMoved {
            entry["click_count"] = event.clickCount
        }
        append(entry)
    }

    override func mouseMoved(with event: NSEvent) { record("moved", event) }
    override func mouseDown(with event: NSEvent) { record("down", event) }
    override func mouseUp(with event: NSEvent) { record("up", event) }
    override func otherMouseDown(with event: NSEvent) { record("middle_down", event) }
    override func otherMouseUp(with event: NSEvent) { record("middle_up", event) }
}

@main
struct CuaAppKitHarness {
    static func main() {
        let app = NSApplication.shared
        app.setActivationPolicy(.regular)
        if let directory = ProcessInfo.processInfo.environment["CUA_APPKIT_SNAPSHOT_DIR"] {
            let fixture = SnapshotPublicationFixture(directory: URL(fileURLWithPath: directory))
            fixture.show()
            app.activate(ignoringOtherApps: true)
            app.run()
            withExtendedLifetime(fixture) {}
            return
        }
        let controller = HarnessWindowController()
        installMenuBar(target: controller)
        controller.show()
        if ProcessInfo.processInfo.environment["CUA_APPKIT_KEEP_ORDERED_FRONT"] == "1" {
            _ = Timer.scheduledTimer(withTimeInterval: 0.01, repeats: true) { [weak window = controller.window] _ in
                window?.orderFrontRegardless()
            }
        }
        if let path = ProcessInfo.processInfo.environment["CUA_APPKIT_POINTER_ORACLE"] {
            let receiver = SingleClickReceiver(
                frame: controller.window.contentView!.bounds,
                journal: URL(fileURLWithPath: path)
            )
            controller.window.contentView = receiver
            receiver.append([
                "kind": "ready",
                "window_id": controller.window.windowNumber,
                "width": controller.window.frame.width,
                "height": controller.window.frame.height
            ])
        }
        // An untitled borderless child window over the receiver's top-left
        // quarter, like Chrome's omnibox dropdown (issue #4242). Pointer
        // events it receives go to the same journal, tagged with its id.
        var popupWindow: NSWindow?
        if let path = ProcessInfo.processInfo.environment["CUA_APPKIT_POINTER_ORACLE"],
           ProcessInfo.processInfo.environment["CUA_APPKIT_POPUP_OVER_RECEIVER"] == "1" {
            let parent = controller.window
            let content = parent.contentRect(forFrameRect: parent.frame)
            let popup = NSWindow(
                contentRect: NSRect(
                    x: content.minX, y: content.maxY - content.height / 2,
                    width: content.width / 2, height: content.height / 2),
                styleMask: [.borderless], backing: .buffered, defer: false)
            popup.isReleasedWhenClosed = false
            popup.isRestorable = false
            let receiver = SingleClickReceiver(
                frame: NSRect(origin: .zero, size: popup.frame.size),
                journal: URL(fileURLWithPath: path))
            receiver.layer?.backgroundColor = NSColor.systemOrange.cgColor
            popup.contentView = receiver
            parent.addChildWindow(popup, ordered: .above)
            popupWindow = popup
            receiver.append([
                "kind": "popup_ready",
                "window_id": popup.windowNumber
            ])
        }
        var matrixWindows: BringToFrontMatrixWindows?
        if let mode = ProcessInfo.processInfo.environment["CUA_HARNESS_BRING_TO_FRONT_MODE"] {
            matrixWindows = BringToFrontMatrixWindows(parent: controller.window, mode: mode)
        }
        app.activate(ignoringOtherApps: true)
        writeBringToFrontWindowReport(main: controller.window, matrix: matrixWindows)
        if let delay = ProcessInfo.processInfo.environment["CUA_APPKIT_LAUNCH_DELAY_MS"]
            .flatMap(Double.init), delay > 0 {
            // A slow launch on demand: the titled window is already registered
            // with WindowServer, but the app has not entered its run loop, so
            // it cannot answer accessibility yet. Cold hosted runners reach
            // this state on their own for seconds.
            Thread.sleep(forTimeInterval: delay / 1000)
        }
        app.run()
        _ = matrixWindows
        _ = popupWindow
    }
}
