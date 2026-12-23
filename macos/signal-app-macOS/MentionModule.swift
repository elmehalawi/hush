import AppKit

/// Bridges the @-mention picker to React Native. JS supplies who can be
/// mentioned and owns the list of mentions in the draft; everything the user
/// sees and types against is handled natively by `MentionController`.
@objc(MentionModule)
class MentionModule: RCTEventEmitter {
    private var hasListeners = false

    override init() {
        super.init()
        DispatchQueue.main.async {
            MentionController.shared.onSelect = { [weak self] mention in
                guard let self = self, self.hasListeners else { return }
                self.sendEvent(withName: "onMentionSelected", body: [
                    "start": mention.range.location,
                    "length": mention.range.length,
                    "uuid": mention.uuid,
                    "name": mention.name,
                ])
            }
        }
    }

    @objc override static func requiresMainQueueSetup() -> Bool { false }

    override func supportedEvents() -> [String]! { ["onMentionSelected"] }
    override func startObserving() { hasListeners = true }
    override func stopObserving() { hasListeners = false }

    /// Who can be mentioned in the open chat. Empty turns the picker off.
    @objc(setCandidates:)
    func setCandidates(_ candidates: NSArray) {
        let parsed = candidates.compactMap { item -> MentionCandidate? in
            guard let dict = item as? [String: Any],
                  let uuid = dict["uuid"] as? String,
                  let name = dict["name"] as? String else { return nil }
            return MentionCandidate(uuid: uuid, name: name, avatarPath: dict["avatarPath"] as? String)
        }
        DispatchQueue.main.async { MentionController.shared.candidates = parsed }
    }

    /// Where the mentions are in the draft. `text` is the draft they were
    /// computed against, so positions for text that has since changed are ignored.
    @objc(setMentions:mentions:)
    func setMentions(_ text: String, mentions: NSArray) {
        let parsed = mentions.compactMap { item -> DraftMention? in
            guard let dict = item as? [String: Any],
                  let start = dict["start"] as? Int,
                  let length = dict["length"] as? Int,
                  let uuid = dict["uuid"] as? String,
                  let name = dict["name"] as? String else { return nil }
            return DraftMention(range: NSRange(location: start, length: length), uuid: uuid, name: name)
        }
        DispatchQueue.main.async { MentionController.shared.setMentions(parsed, in: text) }
    }
}

struct MentionCandidate: Equatable {
    let uuid: String
    let name: String
    let avatarPath: String?

    /// How well this person matches what was typed after "@": 0 when the name
    /// starts with it, 1 when a later word does, nil when nothing does.
    func rank(for query: String) -> Int? {
        let options: String.CompareOptions = [.caseInsensitive, .diacriticInsensitive, .anchored]
        if query.isEmpty || name.range(of: query, options: options) != nil { return 0 }
        let words = name.components(separatedBy: CharacterSet.alphanumerics.inverted)
        return words.contains { $0.range(of: query, options: options) != nil } ? 1 : nil
    }
}

struct DraftMention {
    var range: NSRange
    let uuid: String
    let name: String
}

/// Watches the message field for "@…", shows matching people in a popup, and
/// highlights the mentions already in the draft. The field keeps keyboard focus
/// throughout, as with the system's own completion lists. Main thread only.
final class MentionController: NSObject {
    static let shared = MentionController()

    var onSelect: ((DraftMention) -> Void)?
    var candidates: [MentionCandidate] = [] {
        didSet {
            guard candidates != oldValue else { return }
            if panel.isVisible { refresh() }
        }
    }

    private lazy var panel: MentionPanel = {
        let panel = MentionPanel()
        panel.onPick = { [weak self] in self?.insertSelection() }
        return panel
    }()
    private var mentions: [DraftMention] = []
    private weak var mentionsView: NSTextView?
    private weak var activeView: NSTextView?
    /// The "@query" being completed
    private var token: NSRange?
    /// Where an "@" was that the user pressed Escape on; stays closed until
    /// they start another one
    private var dismissedAt: Int?
    private var refreshPending = false

    private static let tokenRegex = try! NSRegularExpression(
        pattern: "(?:^|[^\\p{L}\\p{M}\\p{N}_])(@[-+\\p{L}\\p{M}\\p{N}]*)$")

    private override init() {
        super.init()
        let center = NotificationCenter.default
        center.addObserver(self, selector: #selector(textDidChange(_:)), name: NSText.didChangeNotification, object: nil)
        center.addObserver(self, selector: #selector(selectionDidChange(_:)), name: NSTextView.didChangeSelectionNotification, object: nil)
        for name in [NSWindow.didResignKeyNotification, NSWindow.didResizeNotification, NSWindow.willCloseNotification] {
            center.addObserver(self, selector: #selector(windowDidChange(_:)), name: name, object: nil)
        }
        NSEvent.addLocalMonitorForEvents(matching: [.leftMouseDown, .rightMouseDown]) { [weak self] event in
            if let self = self, self.panel.isVisible, event.window !== self.panel { self.hide() }
            return event
        }
    }

    // MARK: Observing the field

    /// Only React Native's own text input, not search fields or the palette.
    private static func isMessageField(_ view: NSTextView) -> Bool {
        var ancestor = view.superview
        while let current = ancestor {
            if String(describing: type(of: current)).contains("TextInputComponentView") { return true }
            ancestor = current.superview
        }
        return false
    }

    @objc private func textDidChange(_ note: Notification) {
        guard let view = note.object as? NSTextView, Self.isMessageField(view) else { return }
        activeView = view
        scheduleRefresh()
    }

    @objc private func selectionDidChange(_ note: Notification) {
        guard panel.isVisible, let view = note.object as? NSTextView, view === activeView else { return }
        scheduleRefresh()
    }

    @objc private func windowDidChange(_ note: Notification) {
        if panel.isVisible, note.object as? NSWindow === activeView?.window { hide() }
    }

    /// Text and selection notifications arrive mid-edit, so look once it's settled.
    private func scheduleRefresh() {
        guard !refreshPending else { return }
        refreshPending = true
        DispatchQueue.main.async { [weak self] in self?.flushRefresh() }
    }

    private func flushRefresh() {
        guard refreshPending else { return }
        refresh()
    }

    private func refresh() {
        refreshPending = false
        guard let view = activeView, view.window?.firstResponder === view,
              !candidates.isEmpty, !view.hasMarkedText() else {
            hide()
            return
        }
        guard let token = currentToken(in: view) else {
            dismissedAt = nil
            hide()
            return
        }
        guard token.location != dismissedAt else { return }
        dismissedAt = nil

        let query = String((view.string as NSString).substring(with: token).dropFirst())
        let ranked = candidates.compactMap { c in c.rank(for: query).map { (rank: $0, candidate: c) } }
        let matches = ranked.filter { $0.rank == 0 }.map(\.candidate) + ranked.filter { $0.rank == 1 }.map(\.candidate)
        guard !matches.isEmpty else {
            hide()
            return
        }
        self.token = token
        panel.show(matches, above: view, at: token)
    }

    private func currentToken(in view: NSTextView) -> NSRange? {
        let caret = view.selectedRange()
        guard caret.length == 0 else { return nil }
        let head = NSRange(location: 0, length: caret.location)
        guard let match = Self.tokenRegex.firstMatch(in: view.string, range: head) else { return nil }
        let token = match.range(at: 1)
        // The caret sitting at the end of a finished mention isn't a new one
        let isMention = validMentions(in: view).contains { NSIntersectionRange($0.range, token).length > 0 }
        return isMention ? nil : token
    }

    private func hide() {
        token = nil
        if panel.isVisible { panel.dismiss() }
    }

    // MARK: Keys

    /// Called from the app's key monitor before anything else sees the event.
    /// Returns true when the key was for the picker or a mention.
    func handleKey(_ event: NSEvent) -> Bool {
        if refreshPending { flushRefresh() }
        guard let view = event.window?.firstResponder as? NSTextView, view === activeView,
              !view.hasMarkedText() else { return false }
        let mods = event.modifierFlags.intersection([.command, .control, .option, .shift])

        if panel.isVisible {
            switch (event.keyCode, mods) {
            case (125, []): panel.moveSelection(by: 1); return true
            case (126, []): panel.moveSelection(by: -1); return true
            case (36, []), (76, []), (48, []): // Return, keypad Enter, Tab
                insertSelection()
                return true
            case (53, []): // Escape
                dismissedAt = token?.location
                hide()
                return true
            case (_, .control) where event.charactersIgnoringModifiers == "n":
                panel.moveSelection(by: 1); return true
            case (_, .control) where event.charactersIgnoringModifiers == "p":
                panel.moveSelection(by: -1); return true
            default: break
            }
        }

        // Delete takes out a whole mention, rather than nibbling at the name
        if event.keyCode == 51 || event.keyCode == 117, mods.isEmpty || mods == .option {
            let caret = view.selectedRange()
            guard caret.length == 0 else { return false }
            let backward = event.keyCode == 51
            if let mention = validMentions(in: view).first(where: {
                (backward ? NSMaxRange($0.range) : $0.range.location) == caret.location
            }) {
                view.insertText("", replacementRange: mention.range)
                return true
            }
        }
        return false
    }

    private func insertSelection() {
        guard let view = activeView, let token = token, let picked = panel.selected,
              NSMaxRange(token) <= (view.string as NSString).length else {
            hide()
            return
        }
        hide()
        let label = "@\(picked.name)"
        let mention = DraftMention(
            range: NSRange(location: token.location, length: (label as NSString).length),
            uuid: picked.uuid, name: picked.name)
        // Tell JS first, so it knows who this is by the time the text arrives
        onSelect?(mention)
        let next = NSMaxRange(token)
        let text = view.string as NSString
        let spaceFollows = next < text.length && text.character(at: next) == 0x20
        view.breakUndoCoalescing()
        view.insertText(spaceFollows ? label : label + " ", replacementRange: token)
        if spaceFollows { view.setSelectedRange(NSRange(location: NSMaxRange(mention.range) + 1, length: 0)) }
        view.breakUndoCoalescing()
    }

    // MARK: Highlighting

    func setMentions(_ new: [DraftMention], in text: String) {
        guard let view = activeView, view.string == text else { return }
        mentions = new
        mentionsView = view
        highlight(view)
    }

    /// Mentions whose name is still where we last knew it to be.
    private func validMentions(in view: NSTextView) -> [DraftMention] {
        guard view === mentionsView else { return [] }
        let text = view.string as NSString
        return mentions.filter {
            NSMaxRange($0.range) <= text.length && text.substring(with: $0.range) == "@\($0.name)"
        }
    }

    /// Temporary attributes only affect drawing, so this can't disturb the text
    /// React Native manages, nor leak the styling into what's typed next.
    private func highlight(_ view: NSTextView) {
        guard let layout = view.layoutManager else { return }
        let all = NSRange(location: 0, length: (view.string as NSString).length)
        layout.removeTemporaryAttribute(.foregroundColor, forCharacterRange: all)
        layout.removeTemporaryAttribute(.backgroundColor, forCharacterRange: all)
        for mention in validMentions(in: view) {
            layout.addTemporaryAttributes([
                .foregroundColor: NSColor.controlAccentColor,
                .backgroundColor: NSColor.controlAccentColor.withAlphaComponent(0.15),
            ], forCharacterRange: mention.range)
        }
    }
}

// MARK: - Popup

/// A list of people floating above the message field. Never takes focus.
final class MentionPanel: NSPanel, NSTableViewDataSource, NSTableViewDelegate {
    var onPick: (() -> Void)?

    private static let rowHeight: CGFloat = 34
    private static let inset: CGFloat = 5
    private static let maxVisibleRows = 6
    private static let cornerRadius: CGFloat = 14

    private let table = MentionTableView()
    private let scroll = NSScrollView()
    private var rows: [MentionCandidate] = []

    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }

    var selected: MentionCandidate? {
        rows.indices.contains(table.selectedRow) ? rows[table.selectedRow] : nil
    }

    init() {
        super.init(contentRect: .zero, styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: true)
        isOpaque = false
        backgroundColor = .clear
        hasShadow = true
        isReleasedWhenClosed = false
        animationBehavior = .none

        let column = NSTableColumn(identifier: .init("person"))
        column.resizingMask = .autoresizingMask
        table.addTableColumn(column)
        table.headerView = nil
        table.style = .plain
        table.backgroundColor = .clear
        table.rowHeight = Self.rowHeight
        table.intercellSpacing = .zero
        table.columnAutoresizingStyle = .lastColumnOnlyAutoresizingStyle
        table.dataSource = self
        table.delegate = self
        table.target = self
        table.action = #selector(rowClicked)
        table.setAccessibilityLabel("People to mention")

        scroll.documentView = table
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.scrollerStyle = .overlay
        scroll.autohidesScrollers = true
        scroll.automaticallyAdjustsContentInsets = false
        scroll.translatesAutoresizingMaskIntoConstraints = false

        let content = NSView()
        content.addSubview(scroll)
        NSLayoutConstraint.activate([
            scroll.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            scroll.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            scroll.topAnchor.constraint(equalTo: content.topAnchor, constant: Self.inset),
            scroll.bottomAnchor.constraint(equalTo: content.bottomAnchor, constant: -Self.inset),
        ])
        let glass = NSGlassEffectView()
        glass.cornerRadius = Self.cornerRadius
        glass.contentView = content
        contentView = glass
    }

    func show(_ people: [MentionCandidate], above view: NSTextView, at token: NSRange) {
        guard let window = view.window else { return }
        let wasVisible = isVisible
        if people != rows || !wasVisible {
            rows = people
            table.reloadData()
            select(0)
        }

        // Hang off the "@", just clear of the top of the message field
        let nameFont = NSFont.systemFont(ofSize: 13)
        let widest = people.map { ($0.name as NSString).size(withAttributes: [.font: nameFont]).width }.max() ?? 0
        let width = min(max(ceil(widest) + 64, 200), 320)
        let visibleRows = min(people.count, Self.maxVisibleRows)
        let height = CGFloat(visibleRows) * Self.rowHeight + Self.inset * 2
        let anchor = view.firstRect(forCharacterRange: NSRange(location: token.location, length: 1), actualRange: nil)
        let field = window.convertToScreen(view.convert(view.visibleRect, to: nil))
        var origin = NSPoint(x: anchor.minX - 14, y: max(anchor.maxY, field.maxY) + 8)
        let bounds = window.frame.intersection(window.screen?.visibleFrame ?? window.frame)
        origin.x = max(bounds.minX + 8, min(origin.x, bounds.maxX - width - 8))
        appearance = view.effectiveAppearance
        setFrame(NSRect(x: origin.x, y: origin.y, width: width, height: height), display: true)
        table.sizeLastColumnToFit()

        if !wasVisible {
            alphaValue = 0
            window.addChildWindow(self, ordered: .above)
            NSAnimationContext.runAnimationGroup { context in
                context.duration = 0.1
                animator().alphaValue = 1
            }
        }
        invalidateShadow()
    }

    func dismiss() {
        parent?.removeChildWindow(self)
        orderOut(nil)
        rows = []
    }

    func moveSelection(by offset: Int) {
        guard !rows.isEmpty else { return }
        select((table.selectedRow + offset + rows.count) % rows.count)
    }

    private func select(_ row: Int) {
        guard rows.indices.contains(row) else { return }
        table.selectRowIndexes([row], byExtendingSelection: false)
        table.scrollRowToVisible(row)
        // Focus stays in the message field, so VoiceOver has to be told
        NSAccessibility.post(element: NSApp as Any, notification: .announcementRequested, userInfo: [
            .announcement: rows[row].name,
            .priority: NSAccessibilityPriorityLevel.high.rawValue,
        ])
    }

    @objc private func rowClicked() {
        if table.clickedRow >= 0 { onPick?() }
    }

    func numberOfRows(in tableView: NSTableView) -> Int { rows.count }

    func tableView(_ tableView: NSTableView, rowViewForRow row: Int) -> NSTableRowView? { MentionRowView() }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        MentionCellView(rows[row])
    }
}

/// Follows the pointer like a menu, and responds to the first click even though
/// the popup is never the key window.
private final class MentionTableView: NSTableView {
    override var acceptsFirstResponder: Bool { false }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.filter { $0.owner === self }.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseMoved, .activeAlways, .inVisibleRect], owner: self))
    }

    override func mouseMoved(with event: NSEvent) {
        let row = self.row(at: convert(event.locationInWindow, from: nil))
        if row >= 0, row != selectedRow { selectRowIndexes([row], byExtendingSelection: false) }
    }
}

private final class MentionRowView: NSTableRowView {
    // The popup isn't key, but its selection is live
    override var isEmphasized: Bool { get { true } set {} }
    override var interiorBackgroundStyle: NSView.BackgroundStyle { isSelected ? .emphasized : .normal }

    override func drawSelection(in dirtyRect: NSRect) {
        NSColor.selectedContentBackgroundColor.setFill()
        NSBezierPath(roundedRect: bounds.insetBy(dx: 5, dy: 0), xRadius: 9, yRadius: 9).fill()
    }
}

private final class MentionCellView: NSTableCellView {
    init(_ person: MentionCandidate) {
        super.init(frame: .zero)
        let avatar = NSImageView()
        avatar.image = Self.avatar(for: person)
        avatar.imageScaling = .scaleProportionallyUpOrDown
        let name = NSTextField(labelWithString: person.name)
        name.font = .systemFont(ofSize: 13)
        name.lineBreakMode = .byTruncatingTail
        name.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        for view in [avatar, name] {
            view.translatesAutoresizingMaskIntoConstraints = false
            addSubview(view)
        }
        textField = name
        imageView = avatar
        NSLayoutConstraint.activate([
            avatar.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 12),
            avatar.centerYAnchor.constraint(equalTo: centerYAnchor),
            avatar.widthAnchor.constraint(equalToConstant: 24),
            avatar.heightAnchor.constraint(equalToConstant: 24),
            name.leadingAnchor.constraint(equalTo: avatar.trailingAnchor, constant: 8),
            name.trailingAnchor.constraint(lessThanOrEqualTo: trailingAnchor, constant: -14),
            name.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    /// The person's photo cropped to a circle, or their initial.
    private static func avatar(for person: MentionCandidate) -> NSImage {
        let photo = person.avatarPath.flatMap(NSImage.init(contentsOfFile:))
        return NSImage(size: NSSize(width: 24, height: 24), flipped: false) { rect in
            NSBezierPath(ovalIn: rect).addClip()
            if let photo = photo, photo.size.width > 0, photo.size.height > 0 {
                let side = min(photo.size.width, photo.size.height)
                let square = NSRect(x: (photo.size.width - side) / 2, y: (photo.size.height - side) / 2, width: side, height: side)
                photo.draw(in: rect, from: square, operation: .sourceOver, fraction: 1)
            } else {
                NSColor(red: 0.42, green: 0.62, blue: 0.95, alpha: 1).setFill()
                rect.fill()
                let initial = person.name.prefix(1).uppercased() as NSString
                let attributes: [NSAttributedString.Key: Any] = [
                    .font: NSFont.systemFont(ofSize: 12, weight: .medium), .foregroundColor: NSColor.white,
                ]
                let size = initial.size(withAttributes: attributes)
                initial.draw(at: NSPoint(x: rect.midX - size.width / 2, y: rect.midY - size.height / 2), withAttributes: attributes)
            }
            return true
        }
    }
}
