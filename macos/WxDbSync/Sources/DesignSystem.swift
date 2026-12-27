import AppKit
import SwiftUI

/// Design tokens matching `design-tokens.json` and `Assets.xcassets/Colors/Wx*.colorset`.
/// Loads asset-catalog colors in the compiled `.app` bundle and falls back to exact 4-appearance
/// dynamic `NSColor` definitions during headless `swift test`.
enum DS {
    private typealias RGBA = (CGFloat, CGFloat, CGFloat, CGFloat)

    private static func hex(_ rgb: UInt32, alpha: CGFloat = 1.0) -> RGBA {
        (
            CGFloat((rgb >> 16) & 0xFF) / 255.0,
            CGFloat((rgb >> 8) & 0xFF) / 255.0,
            CGFloat(rgb & 0xFF) / 255.0,
            alpha
        )
    }

    private static func assetColor(
        _ name: String,
        light: RGBA,
        dark: RGBA,
        lightHC: RGBA? = nil,
        darkHC: RGBA? = nil
    ) -> Color {
        if let catalog = NSColor(named: NSColor.Name(name)) {
            return Color(nsColor: catalog)
        }
        return dynamic(light: light, dark: dark, lightHC: lightHC ?? light, darkHC: darkHC ?? dark)
    }

    private static func dynamic(
        light: RGBA,
        dark: RGBA,
        lightHC: RGBA,
        darkHC: RGBA
    ) -> Color {
        Color(nsColor: NSColor(name: nil) { appearance in
            let match = appearance.bestMatch(from: [
                .accessibilityHighContrastDarkAqua,
                .accessibilityHighContrastVibrantDark,
                .accessibilityHighContrastAqua,
                .accessibilityHighContrastVibrantLight,
                .darkAqua,
                .vibrantDark,
                .aqua,
                .vibrantLight,
            ])
            let c: RGBA
            switch match {
            case .accessibilityHighContrastDarkAqua, .accessibilityHighContrastVibrantDark:
                c = darkHC
            case .accessibilityHighContrastAqua, .accessibilityHighContrastVibrantLight:
                c = lightHC
            case .darkAqua, .vibrantDark:
                c = dark
            default:
                c = light
            }
            return NSColor(srgbRed: c.0, green: c.1, blue: c.2, alpha: c.3)
        })
    }

    // MARK: - 22 Asset Catalog Color Tokens

    static let window = assetColor(
        "WxWindow",
        light: hex(0xFFFFFF),
        dark: hex(0x1E1E20)
    )
    static let groupFill = assetColor(
        "WxGroupFill",
        light: hex(0x000000, alpha: 0.038),
        dark: hex(0xFFFFFF, alpha: 0.055),
        lightHC: hex(0x000000, alpha: 0.05),
        darkHC: hex(0xFFFFFF, alpha: 0.08)
    )
    static let tile = assetColor(
        "WxTile",
        light: hex(0xFFFFFF),
        dark: hex(0x3A3A3F)
    )
    static let secondaryLabel = assetColor(
        "WxSecondaryLabel",
        light: hex(0x5C5C61),
        dark: hex(0xAEAEB2),
        lightHC: hex(0x38383C),
        darkHC: hex(0xDADADE)
    )
    static let tertiaryLabel = assetColor(
        "WxTertiaryLabel",
        light: hex(0x8A8A8F),
        dark: hex(0x8E8E93),
        lightHC: hex(0x5C5C61),
        darkHC: hex(0xB4B4BA)
    )
    static let separator = assetColor(
        "WxSeparator",
        light: hex(0x000000, alpha: 0.08),
        dark: hex(0xFFFFFF, alpha: 0.09),
        lightHC: hex(0x000000, alpha: 0.32),
        darkHC: hex(0xFFFFFF, alpha: 0.40)
    )
    static let accentText = assetColor(
        "WxAccentText",
        light: hex(0x0068D6),
        dark: hex(0x5AB4FF),
        lightHC: hex(0x0049AD),
        darkHC: hex(0x9AD3FF)
    )
    static let accentTint = assetColor(
        "WxAccentTint",
        light: hex(0x0088FF, alpha: 0.12),
        dark: hex(0x0091FF, alpha: 0.20)
    )
    static let action = assetColor(
        "WxAction",
        light: hex(0x0071E3),
        dark: hex(0x0071E3),
        lightHC: hex(0x0053B3),
        darkHC: hex(0x0A64C8)
    )
    static let greenText = assetColor(
        "WxGreenText",
        light: hex(0x1A7F37),
        dark: hex(0x4CDB72),
        lightHC: hex(0x00591F),
        darkHC: hex(0x8CF0A8)
    )
    static let greenTint = assetColor(
        "WxGreenTint",
        light: hex(0x34C759, alpha: 0.14),
        dark: hex(0x30D158, alpha: 0.15)
    )
    static let greenFill = assetColor(
        "WxGreenFill",
        light: hex(0x24A148),
        dark: hex(0x24A148),
        lightHC: hex(0x00702B),
        darkHC: hex(0x00702B)
    )
    static let orangeText = assetColor(
        "WxOrangeText",
        light: hex(0xA64B00),
        dark: hex(0xFFA552),
        lightHC: hex(0x7A3500),
        darkHC: hex(0xFFC793)
    )
    static let orangeTint = assetColor(
        "WxOrangeTint",
        light: hex(0xFF8D28, alpha: 0.15),
        dark: hex(0xFF9230, alpha: 0.16)
    )
    static let orangeFill = assetColor(
        "WxOrangeFill",
        light: hex(0xB35500),
        dark: hex(0xB35500),
        lightHC: hex(0x8A3D00),
        darkHC: hex(0x8A3D00)
    )
    static let redText = assetColor(
        "WxRedText",
        light: hex(0xC8001A),
        dark: hex(0xFF8A8C),
        lightHC: hex(0x9E0012),
        darkHC: hex(0xFFB3B5)
    )
    static let redTint = assetColor(
        "WxRedTint",
        light: hex(0xFF383C, alpha: 0.10),
        dark: hex(0xFF4245, alpha: 0.16)
    )
    static let redFill = assetColor(
        "WxRedFill",
        light: hex(0xE0242B),
        dark: hex(0xE0242B),
        lightHC: hex(0xB3001B),
        darkHC: hex(0xB3001B)
    )
    static let neutralFill = assetColor(
        "WxNeutralFill",
        light: hex(0x6E6E73),
        dark: hex(0x6E6E73),
        lightHC: hex(0x55555A),
        darkHC: hex(0x55555A)
    )
    static let sunken = assetColor(
        "WxSunken",
        light: hex(0x000000, alpha: 0.05),
        dark: hex(0xFFFFFF, alpha: 0.07)
    )
    static let track = assetColor(
        "WxTrack",
        light: hex(0x000000, alpha: 0.09),
        dark: hex(0xFFFFFF, alpha: 0.13),
        lightHC: hex(0x000000, alpha: 0.24),
        darkHC: hex(0xFFFFFF, alpha: 0.30)
    )
    static let flowIdle = assetColor(
        "WxFlowIdle",
        light: hex(0xC2C2C8),
        dark: hex(0x55555B),
        lightHC: hex(0x77777D),
        darkHC: hex(0x8E8E93)
    )

    // MARK: - Additional System-Aligned Semantic Tokens

    static let accent = dynamic(
        light: hex(0x0088FF),
        dark: hex(0x0091FF),
        lightHC: hex(0x1E6EF4),
        darkHC: hex(0x5CB8FF)
    )
    static let orange = dynamic(
        light: hex(0xFF8D28),
        dark: hex(0xFF9230),
        lightHC: hex(0xC55300),
        darkHC: hex(0xFFA056)
    )
    static let red = dynamic(
        light: hex(0xFF383C),
        dark: hex(0xFF4245),
        lightHC: hex(0xE9152D),
        darkHC: hex(0xFF6165)
    )
    static let buttonFill = dynamic(
        light: hex(0x000000, alpha: 0.065),
        dark: hex(0xFFFFFF, alpha: 0.12),
        lightHC: hex(0x000000, alpha: 0.065),
        darkHC: hex(0xFFFFFF, alpha: 0.12)
    )
    static let controlSurface = dynamic(
        light: hex(0xFFFFFF),
        dark: hex(0x3A3A3E),
        lightHC: hex(0xFFFFFF),
        darkHC: hex(0x3A3A3E)
    )
    static let segmentThumb = dynamic(
        light: hex(0xFFFFFF),
        dark: hex(0x5A5A5F),
        lightHC: hex(0xFFFFFF),
        darkHC: hex(0x5A5A5F)
    )
    static let fieldBackground = dynamic(
        light: hex(0xFFFFFF),
        dark: hex(0x1C1C1E),
        lightHC: hex(0xFFFFFF),
        darkHC: hex(0x1C1C1E)
    )
    static let fieldBorder = dynamic(
        light: hex(0x000000, alpha: 0.12),
        dark: hex(0xFFFFFF, alpha: 0.12),
        lightHC: hex(0x000000, alpha: 0.60),
        darkHC: hex(0xFFFFFF, alpha: 0.60)
    )
    static let highContrastBorder = dynamic(
        light: hex(0x000000, alpha: 0.50),
        dark: hex(0xFFFFFF, alpha: 0.50),
        lightHC: hex(0x000000, alpha: 0.50),
        darkHC: hex(0xFFFFFF, alpha: 0.50)
    )
    static let hoverOverlay = dynamic(
        light: hex(0x000000, alpha: 0.045),
        dark: hex(0xFFFFFF, alpha: 0.06),
        lightHC: hex(0x000000, alpha: 0.06),
        darkHC: hex(0xFFFFFF, alpha: 0.08)
    )
    static let pressedOverlay = dynamic(
        light: hex(0x000000, alpha: 0.10),
        dark: hex(0xFFFFFF, alpha: 0.14),
        lightHC: hex(0x000000, alpha: 0.14),
        darkHC: hex(0xFFFFFF, alpha: 0.18)
    )

    // MARK: - Layout Constants (HANDOFF §4.1 & design-tokens.json)

    static let sidebarWidth: CGFloat = 212
    static let pagePaddingX: CGFloat = 32
    static let pagePaddingBottom: CGFloat = 28
    static let headerHeight: CGFloat = 104
    static let headerPaddingTop: CGFloat = 28
    static let secondaryColumnWidth: CGFloat = 332
    static let columnGap: CGFloat = 32
    static let groupRadius: CGFloat = 14
    static let flowBandRadius: CGFloat = 16
    static let flowTileRadius: CGFloat = 12
    static let panelWidth: CGFloat = 340
    static let settingsWidth: CGFloat = 720
    static let onboardingWidth: CGFloat = 640
}

// MARK: - Proportional Column Row Layout (Zero GeometryReader Quirks)

/// Lays out children horizontally with exact proportional widths and zero inter-column ambiguity.
struct ProportionalRowLayout: Layout {
    let weights: [CGFloat]
    var alignment: VerticalAlignment = .top

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let totalWidth = proposal.width ?? 600
        let sum = max(0.001, weights.reduce(0, +))
        var maxHeight: CGFloat = 0
        for (idx, subview) in subviews.enumerated() {
            let w = idx < weights.count ? totalWidth * (weights[idx] / sum) : 0
            let sz = subview.sizeThatFits(ProposedViewSize(width: w, height: proposal.height))
            maxHeight = max(maxHeight, sz.height)
        }
        return CGSize(width: totalWidth, height: maxHeight)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        let sum = max(0.001, weights.reduce(0, +))
        var x = bounds.minX
        for (idx, subview) in subviews.enumerated() {
            let w = idx < weights.count ? bounds.width * (weights[idx] / sum) : 0
            let sz = subview.sizeThatFits(ProposedViewSize(width: w, height: bounds.height))
            let y: CGFloat
            switch alignment {
            case .center:
                y = bounds.minY + (bounds.height - sz.height) / 2
            case .bottom:
                y = bounds.maxY - sz.height
            default:
                y = bounds.minY
            }
            subview.place(
                at: CGPoint(x: x, y: y),
                anchor: .topLeading,
                proposal: ProposedViewSize(width: w, height: sz.height)
            )
            x += w
        }
    }
}

// MARK: - Main Two-Column Grid (Single Source of Truth for x = 916 Alignment Rail)

struct MainGrid<Lead: View, Side: View>: View {
    var alignment: VerticalAlignment = .top
    @ViewBuilder var lead: () -> Lead
    @ViewBuilder var side: () -> Side

    var body: some View {
        HStack(alignment: alignment, spacing: DS.columnGap) {
            lead()
                .frame(maxWidth: .infinity, alignment: .leading)
            side()
                .frame(width: DS.secondaryColumnWidth, alignment: .leading)
        }
    }
}

// MARK: - Subtle Flat Group Container (No Border Unless Increase Contrast)

struct WxGroupBox<Content: View>: View {
    var cornerRadius: CGFloat = DS.groupRadius
    var paddingHorizontal: CGFloat = 16
    var paddingTop: CGFloat = 0
    var paddingBottom: CGFloat = 0
    @Environment(\.colorSchemeContrast) private var contrast
    @ViewBuilder let content: () -> Content

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
        content()
            .padding(.horizontal, paddingHorizontal)
            .padding(.top, paddingTop)
            .padding(.bottom, paddingBottom)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(DS.groupFill, in: shape)
            .overlay {
                if contrast == .increased {
                    shape.strokeBorder(DS.highContrastBorder, lineWidth: 1)
                }
            }
    }
}

// MARK: - 1pt Semantic Separator

struct WxDivider: View {
    var body: some View {
        Rectangle()
            .fill(DS.separator)
            .frame(height: 1)
    }
}

// MARK: - Status Orb (No Halo Ring — 44pt Header / 38pt Menu Bar Panel)

struct StatusOrb: View {
    let status: AppStatus
    var size: CGFloat = 44
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var fillColor: Color {
        switch status {
        case .healthy: DS.greenFill
        case .syncing: DS.action
        case .offline: DS.orangeFill
        case .authError, .serviceUnavailable: DS.redFill
        case .paused, .setup: DS.neutralFill
        }
    }

    private var iconName: String {
        switch status {
        case .healthy: "checkmark"
        case .syncing: "arrow.triangle.2.circlepath"
        case .offline: "wifi.slash"
        case .authError: "key"
        case .serviceUnavailable: "exclamationmark.icloud"
        case .paused: "pause"
        case .setup: "gearshape"
        }
    }

    private var iconSize: CGFloat {
        let isCompact = size <= 38
        switch status {
        case .authError, .paused:
            return isCompact ? 17 : 20
        default:
            return isCompact ? 19 : 22
        }
    }

    var body: some View {
        ZStack {
            Circle()
                .fill(fillColor)
                .frame(width: size, height: size)
            Image(systemName: iconName)
                .font(.system(size: iconSize, weight: .semibold))
                .foregroundStyle(.white)
        }
        .frame(width: size, height: size)
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.28), value: status)
        .accessibilityHidden(true)
    }
}

// MARK: - Circular Status Indicator (16pt / 18pt / 20pt / 22pt)

enum CheckIconState: Equatable {
    case ok
    case bad
    case running
    case skipped
    case pendingOutline
}

struct WxCheckDot: View {
    let state: CheckIconState
    var size: CGFloat = 18
    var accessibilityLabelText: String?

    var body: some View {
        ZStack {
            switch state {
            case .ok:
                Circle().fill(DS.greenFill)
                Image(systemName: "checkmark")
                    .font(.system(size: size * 0.56, weight: .bold))
                    .foregroundStyle(.white)
            case .bad:
                Circle().fill(DS.redFill)
                Image(systemName: "xmark")
                    .font(.system(size: size * 0.56, weight: .bold))
                    .foregroundStyle(.white)
            case .running:
                Circle().fill(DS.accentTint)
                WxSpinnerArc(size: size * 0.52, lineWidth: 1.8, color: DS.accent)
            case .skipped:
                Circle().fill(DS.neutralFill)
                Image(systemName: "minus")
                    .font(.system(size: size * 0.56, weight: .bold))
                    .foregroundStyle(.white)
            case .pendingOutline:
                Circle().strokeBorder(DS.tertiaryLabel, lineWidth: 1.5)
            }
        }
        .frame(width: size, height: size)
        .accessibilityLabel(accessibilityLabelText ?? defaultLabel)
    }

    private var defaultLabel: String {
        switch state {
        case .ok: "通过"
        case .bad: "失败"
        case .running: "检查中"
        case .skipped: "未检查"
        case .pendingOutline: "等待"
        }
    }
}

// MARK: - Reduce-Motion-Aware Spinning Arc (1s linear)

struct WxSpinnerArc: View {
    var size: CGFloat = 16
    var lineWidth: CGFloat = 2.4
    var color: Color = DS.accent
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        if reduceMotion {
            Circle()
                .trim(from: 0, to: 0.72)
                .stroke(color, style: StrokeStyle(lineWidth: lineWidth, lineCap: .round))
                .rotationEffect(.degrees(-90))
                .frame(width: size, height: size)
        } else {
            TimelineView(.animation) { context in
                let angle = context.date.timeIntervalSinceReferenceDate
                    .truncatingRemainder(dividingBy: 1.0) * 360.0
                Circle()
                    .trim(from: 0, to: 0.72)
                    .stroke(color, style: StrokeStyle(lineWidth: lineWidth, lineCap: .round))
                    .rotationEffect(.degrees(angle - 90))
                    .frame(width: size, height: size)
            }
        }
    }
}

// MARK: - App Logo (Auto Light / Dark via Assets.xcassets/WxLogo)

struct WxLogoView: View {
    let size: CGFloat

    private static let hasCompiledAssets: Bool = {
        Bundle.main.url(forResource: "Assets", withExtension: "car") != nil
    }()

    var body: some View {
        Group {
            if Self.hasCompiledAssets {
                Image("WxLogo")
                    .resizable()
                    .interpolation(.high)
                    .aspectRatio(contentMode: .fit)
            } else if let named = NSImage(named: NSImage.Name("WxLogo")) {
                Image(nsImage: named)
                    .resizable()
                    .interpolation(.high)
                    .aspectRatio(contentMode: .fit)
            } else {
                Image(nsImage: NSApp.applicationIconImage)
                    .resizable()
                    .interpolation(.high)
                    .aspectRatio(contentMode: .fit)
            }
        }
        .frame(width: size, height: size)
        .accessibilityLabel("WxDbSync")
    }
}

// MARK: - Equal-Width Horizontal Layout & Neutral Capsule Segmented Control (HANDOFF §1, §4.5–4.7, §6)

/// Lays out children horizontally with strictly equal width matching the widest child.
struct EqualWidthHStack: Layout {
    var spacing: CGFloat = 0

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        guard !subviews.isEmpty else { return .zero }
        var maxWidth: CGFloat = 0
        var maxHeight: CGFloat = 0
        for subview in subviews {
            let sz = subview.sizeThatFits(.unspecified)
            maxWidth = max(maxWidth, ceil(sz.width))
            maxHeight = max(maxHeight, sz.height)
        }
        let count = CGFloat(subviews.count)
        let totalSpacing = spacing * max(0, count - 1)
        return CGSize(width: maxWidth * count + totalSpacing, height: maxHeight)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        guard !subviews.isEmpty else { return }
        let count = CGFloat(subviews.count)
        let totalSpacing = spacing * max(0, count - 1)
        let itemWidth = max(0, (bounds.width - totalSpacing) / count)
        var x = bounds.minX
        for subview in subviews {
            subview.place(
                at: CGPoint(x: x, y: bounds.midY),
                anchor: .leading,
                proposal: ProposedViewSize(width: itemWidth, height: bounds.height)
            )
            x += itemWidth + spacing
        }
    }
}

struct WxSegmentOption<Value: Hashable>: Identifiable {
    let value: Value
    let label: String
    var isDisabled: Bool = false
    var id: Value { value }
}

struct WxSegmentedPicker<Selection: Hashable>: View {
    let options: [WxSegmentOption<Selection>]
    @Binding var selection: Selection
    var accessibilityLabelText: String = "分段选择"

    @Environment(\.isEnabled) private var isEnabled
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.colorSchemeContrast) private var contrast
    @Namespace private var thumbNamespace
    @State private var hoveredValue: Selection?
    @State private var isDragging = false
    @State private var dragTargetIndex: Int?
    @State private var trackWidth: CGFloat = 0

    private var displayedSelection: Selection {
        if let idx = dragTargetIndex, options.indices.contains(idx) {
            return options[idx].value
        }
        return selection
    }

    var body: some View {
        let activeValue = displayedSelection

        EqualWidthHStack(spacing: 0) {
            ForEach(options) { option in
                let isSelected = option.value == activeValue
                let segmentEnabled = isEnabled && !option.isDisabled
                Button {
                    guard segmentEnabled, selection != option.value else { return }
                    selection = option.value
                } label: {
                    Text(option.label)
                        .font(.system(size: 12, weight: .medium))
                        .foregroundStyle(Color.primary)
                        .opacity(option.isDisabled ? 0.42 : 1.0)
                        .monospacedDigit()
                        .lineLimit(1)
                        .padding(.horizontal, 13)
                        .frame(height: 26)
                        .frame(maxWidth: .infinity)
                        .background {
                            if isSelected {
                                Capsule()
                                    .fill(
                                        isDragging
                                            ? DS.segmentThumb.opacity(colorScheme == .dark ? 0.72 : 0.78)
                                            : DS.segmentThumb
                                    )
                                    .overlay {
                                        if isDragging {
                                            Capsule().fill(.ultraThinMaterial.opacity(0.45))
                                        }
                                    }
                                    .shadow(
                                        color: Color.black.opacity(
                                            isDragging
                                                ? (colorScheme == .dark ? 0.36 : 0.22)
                                                : (colorScheme == .dark ? 0.28 : 0.16)
                                        ),
                                        radius: isDragging ? 4 : 2.5,
                                        x: 0,
                                        y: isDragging ? 1.5 : 1
                                    )
                                    .overlay {
                                        if contrast == .increased {
                                            Capsule().strokeBorder(DS.fieldBorder, lineWidth: 1)
                                        } else if isDragging {
                                            Capsule().strokeBorder(
                                                Color.white.opacity(colorScheme == .dark ? 0.28 : 0.65),
                                                lineWidth: 0.75
                                            )
                                        }
                                    }
                                    .scaleEffect(isDragging && !reduceMotion ? 1.03 : 1.0)
                                    .matchedGeometryEffect(id: "seg-thumb", in: thumbNamespace)
                            } else if hoveredValue == option.value && segmentEnabled && !isDragging {
                                Capsule().fill(DS.hoverOverlay)
                            }
                        }
                        .contentShape(Capsule())
                }
                .buttonStyle(.plain)
                .disabled(!segmentEnabled)
                .focusable(!option.isDisabled && isEnabled)
                .onHover { hovering in
                    guard segmentEnabled else {
                        if hoveredValue == option.value { hoveredValue = nil }
                        return
                    }
                    hoveredValue = hovering ? option.value : (hoveredValue == option.value ? nil : hoveredValue)
                }
                .accessibilityAddTraits(isSelected ? [.isSelected] : [])
            }
        }
        .onGeometryChange(for: CGFloat.self) { proxy in
            proxy.size.width
        } action: { newWidth in
            if newWidth > 0 {
                trackWidth = newWidth
            }
        }
        .simultaneousGesture(
            DragGesture(minimumDistance: 0)
                .onChanged { value in
                    guard let idx = segmentIndex(at: value.location.x) else { return }
                    guard !options[idx].isDisabled else { return }
                    if !isDragging {
                        isDragging = true
                    }
                    if dragTargetIndex != idx {
                        dragTargetIndex = idx
                    }
                }
                .onEnded { value in
                    defer {
                        isDragging = false
                        dragTargetIndex = nil
                    }
                    guard isEnabled else { return }
                    let targetIndex: Int?
                    if let idx = segmentIndex(at: value.location.x), !options[idx].isDisabled {
                        targetIndex = idx
                    } else {
                        targetIndex = dragTargetIndex
                    }
                    if let idx = targetIndex, options.indices.contains(idx), !options[idx].isDisabled {
                        if selection != options[idx].value {
                            selection = options[idx].value
                        }
                    }
                }
        )
        .padding(2)
        .animation(
            reduceMotion ? nil : .spring(response: 0.24, dampingFraction: 0.84),
            value: activeValue
        )
        .animation(
            reduceMotion ? nil : .easeOut(duration: 0.14),
            value: isDragging
        )
        .background(DS.sunken, in: Capsule())
        .overlay {
            if contrast == .increased {
                Capsule().strokeBorder(DS.fieldBorder, lineWidth: 1)
            }
        }
        .onKeyPress(.leftArrow) {
            moveSelection(delta: -1)
        }
        .onKeyPress(.rightArrow) {
            moveSelection(delta: 1)
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(accessibilityLabelText)
    }

    private func segmentIndex(at x: CGFloat) -> Int? {
        guard isEnabled, !options.isEmpty, trackWidth > 0 else { return nil }
        let segmentWidth = trackWidth / CGFloat(options.count)
        guard segmentWidth > 0 else { return nil }
        let raw = Int(floor(x / segmentWidth))
        return min(options.count - 1, max(0, raw))
    }

    private func moveSelection(delta: Int) -> KeyPress.Result {
        guard isEnabled, !options.isEmpty,
              let idx = options.firstIndex(where: { $0.value == selection })
        else {
            return .ignored
        }
        for step in 1 ... options.count {
            let candidate = (idx + delta * step + options.count * step) % options.count
            if !options[candidate].isDisabled {
                selection = options[candidate].value
                return .handled
            }
        }
        return .ignored
    }
}

// MARK: - Content-Layer Capsule Buttons (Neutral Gray / Primary Blue)

struct WxCapsuleButtonStyle: ButtonStyle {
    var prominent: Bool = false
    var small: Bool = false
    var height: CGFloat?
    var horizontalPadding: CGFloat?
    @Environment(\.isEnabled) private var isEnabled
    @Environment(\.colorSchemeContrast) private var contrast
    @State private var isHovered = false

    func makeBody(configuration: Configuration) -> some View {
        let resolvedHeight = height ?? (small ? 26 : 30)
        let resolvedPadding = horizontalPadding ?? (small ? 12 : 14)

        configuration.label
            .font(.system(size: small ? 12 : 13, weight: prominent ? .semibold : .medium))
            .foregroundStyle(prominent ? Color.white : Color.primary)
            .opacity(isEnabled ? 1.0 : 0.42)
            .padding(.horizontal, resolvedPadding)
            .frame(height: resolvedHeight)
            .background {
                Capsule()
                    .fill(prominent ? DS.action : DS.buttonFill)
                    .opacity(isEnabled ? 1.0 : (prominent ? 0.45 : 0.78))
                    .overlay {
                        if configuration.isPressed {
                            Capsule().fill(prominent ? Color.black.opacity(0.16) : DS.pressedOverlay)
                        } else if isHovered && isEnabled {
                            Capsule().fill(prominent ? Color.white.opacity(0.10) : DS.hoverOverlay)
                        }
                    }
                    .overlay {
                        if contrast == .increased {
                            Capsule()
                                .strokeBorder(DS.fieldBorder, lineWidth: 1)
                        } else if prominent {
                            Capsule()
                                .strokeBorder(Color.white.opacity(0.24), lineWidth: 0.5)
                        }
                    }
            }
            .shadow(
                color: prominent && isEnabled ? DS.action.opacity(0.24) : .clear,
                radius: prominent ? 6 : 0,
                x: 0,
                y: prominent ? 2 : 0
            )
            .contentShape(Capsule())
            .onHover { isHovered = $0 }
    }
}

// MARK: - Action Text Link (with Hover/High-Contrast Underline & Press Feedback)

struct WxActionLink: View {
    let title: String
    var showChevron: Bool = false
    let action: () -> Void
    @Environment(\.colorSchemeContrast) private var contrast
    @State private var isHovered = false

    var body: some View {
        Button(action: action) {
            HStack(spacing: 2) {
                Text(title)
                    .underline(isHovered || contrast == .increased)
                if showChevron {
                    Image(systemName: "chevron.right")
                        .font(.system(size: 10, weight: .semibold))
                }
            }
            .font(.system(size: 12, weight: .medium))
            .foregroundStyle(DS.accentText)
            .contentShape(Rectangle())
        }
        .buttonStyle(WxPressOpacityButtonStyle())
        .onHover { isHovered = $0 }
    }
}

struct WxPressOpacityButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .opacity(configuration.isPressed ? 0.55 : 1.0)
    }
}

// MARK: - Unified Text & Token Input Fields (30pt Height, 8pt Radius, Semantic Error Border)

struct WxTextField: View {
    let placeholder: String
    @Binding var text: String
    var isError: Bool = false
    var monospaced: Bool = false
    var onSubmit: (() -> Void)?
    var onFocusChange: ((Bool) -> Void)?

    @FocusState private var isFocused: Bool

    private var borderColor: Color {
        if isError { return DS.red }
        if isFocused { return DS.accent }
        return DS.fieldBorder
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 8, style: .continuous)
        HStack(spacing: 0) {
            TextField("", text: $text, prompt: Text(placeholder))
                .labelsHidden()
                .textFieldStyle(.plain)
                .font(monospaced ? .system(size: 12, design: .monospaced) : .system(size: 13))
                .focused($isFocused)
                .frame(maxWidth: .infinity, alignment: .leading)
                .onSubmit { onSubmit?() }
        }
        .padding(.horizontal, 12)
        .frame(height: 30)
        .background(DS.fieldBackground, in: shape)
        .overlay(
            shape
                .strokeBorder(borderColor, lineWidth: (isError || isFocused) ? 1.5 : 1)
                .allowsHitTesting(false)
        )
        .shadow(
            color: isFocused ? (isError ? DS.red : DS.accent).opacity(0.20) : .clear,
            radius: 2,
            x: 0,
            y: 0
        )
        .contentShape(shape)
        .onTapGesture {
            if !isFocused {
                isFocused = true
            }
        }
        .onChange(of: isFocused) { _, focused in
            onFocusChange?(focused)
        }
    }
}

struct WxTokenField: View {
    @Binding var token: String
    @Binding var reveal: Bool
    var isError: Bool = false
    var placeholder: String = "粘贴 Sync Token"
    var onSubmit: (() -> Void)?

    @FocusState private var isFocused: Bool

    private var borderColor: Color {
        if isError { return DS.red }
        if isFocused { return DS.accent }
        return DS.fieldBorder
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 8, style: .continuous)
        HStack(spacing: 4) {
            ZStack(alignment: .leading) {
                if reveal {
                    TextField("", text: $token, prompt: Text(placeholder))
                        .font(.system(size: 13, design: .monospaced))
                        .focused($isFocused)
                } else {
                    SecureField("", text: $token, prompt: Text(placeholder))
                        .font(.system(size: 13))
                        .focused($isFocused)
                }
            }
            .labelsHidden()
            .textFieldStyle(.plain)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .leading)
            .contentShape(Rectangle())
            .onTapGesture {
                if !isFocused {
                    isFocused = true
                }
            }
            .onSubmit { onSubmit?() }

            HStack(spacing: 2) {
                InlineFieldIconButton(
                    systemName: "clipboard",
                    helpText: "从剪贴板粘贴",
                    accessibilityLabelText: "从剪贴板粘贴"
                ) {
                    isFocused = true
                    if let str = NSPasteboard.general.string(forType: .string)?
                        .trimmingCharacters(in: .whitespacesAndNewlines),
                       !str.isEmpty
                    {
                        token = str
                    }
                }

                InlineFieldIconButton(
                    systemName: reveal ? "eye.slash" : "eye",
                    helpText: "显示或隐藏",
                    accessibilityLabelText: "显示或隐藏 Token"
                ) {
                    let wasFocused = isFocused
                    reveal.toggle()
                    if wasFocused {
                        DispatchQueue.main.async {
                            isFocused = true
                        }
                    }
                }
            }
        }
        .padding(.leading, 12)
        .padding(.trailing, 5)
        .frame(height: 30)
        .background(DS.fieldBackground, in: shape)
        .overlay(
            shape
                .strokeBorder(borderColor, lineWidth: (isError || isFocused) ? 1.5 : 1)
                .allowsHitTesting(false)
        )
        .shadow(
            color: isFocused ? (isError ? DS.red : DS.accent).opacity(0.20) : .clear,
            radius: 2,
            x: 0,
            y: 0
        )
    }
}

private struct InlineFieldIconButton: View {
    let systemName: String
    let helpText: String
    let accessibilityLabelText: String
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Image(systemName: systemName)
                .font(.system(size: 13, weight: .regular))
                .frame(width: 26, height: 22)
        }
        .buttonStyle(InlineFieldIconButtonStyle())
        .help(helpText)
        .accessibilityLabel(accessibilityLabelText)
    }
}

private struct InlineFieldIconButtonStyle: ButtonStyle {
    @State private var isHovered = false

    func makeBody(configuration: Configuration) -> some View {
        let shape = RoundedRectangle(cornerRadius: 6, style: .continuous)
        configuration.label
            .foregroundStyle((isHovered || configuration.isPressed) ? Color.primary : DS.secondaryLabel)
            .background(
                configuration.isPressed
                    ? DS.pressedOverlay
                    : (isHovered ? DS.hoverOverlay : .clear),
                in: shape
            )
            .contentShape(shape)
            .onHover { isHovered = $0 }
    }
}

// MARK: - Horizontal Progress Track (6pt Height)

struct WxProgressTrack: View {
    let fraction: Double
    let tint: Color
    var height: CGFloat = 6
    var accessibilityLabelText: String = "进度"
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let clamped = min(1.0, max(0.0, fraction))
        GeometryReader { geo in
            let fillWidth = clamped > 0 ? max(height, geo.size.width * clamped) : 0
            ZStack(alignment: .leading) {
                Capsule().fill(DS.track)
                Capsule()
                    .fill(tint)
                    .frame(width: fillWidth)
                    .animation(reduceMotion ? nil : .linear(duration: 0.25), value: clamped)
            }
        }
        .frame(height: height)
        .accessibilityLabel(accessibilityLabelText)
        .accessibilityValue("\(Int((clamped * 100).rounded()))%")
    }
}

// MARK: - Window Drag Handle for Hidden-Titlebar Status Header

struct WindowDragHandle: NSViewRepresentable {
    func makeNSView(context: Context) -> NSView {
        DraggableHeaderNSView()
    }

    func updateNSView(_ nsView: NSView, context: Context) {}

    private final class DraggableHeaderNSView: NSView {
        override var mouseDownCanMoveWindow: Bool { true }

        override func mouseDown(with event: NSEvent) {
            window?.performDrag(with: event)
        }
    }
}

/// Configures a fixed-width seamless hidden-titlebar `NSWindow` once and smoothly animates height
/// changes with the window's top edge (`frame.maxY`) locked in place so headers and tab bars never jump.
struct TopPinnedWindowChromeConfigurator: NSViewRepresentable {
    let title: String
    let width: CGFloat
    let contentHeight: CGFloat
    let reduceMotion: Bool

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        apply(to: view, coordinator: context.coordinator)
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {
        apply(to: nsView, coordinator: context.coordinator)
    }

    private func apply(to view: NSView, coordinator: Coordinator) {
        let nextTitle = title
        let fixedWidth = width
        let nextContentHeight = contentHeight
        let shouldReduceMotion = reduceMotion

        DispatchQueue.main.async {
            guard let window = view.window else { return }
            let windowID = ObjectIdentifier(window)
            if coordinator.configuredWindowID != windowID {
                coordinator.configuredWindowID = windowID
                coordinator.hasAppliedInitialFrame = false
                coordinator.lastAppliedWindowHeight = nil
                window.titleVisibility = .hidden
                window.titlebarAppearsTransparent = true
                window.titlebarSeparatorStyle = .none
                window.toolbar = nil
                window.styleMask.insert(.fullSizeContentView)
                window.backgroundColor = NSColor(named: NSColor.Name("WxWindow")) ?? NSColor(DS.window)
                window.isMovableByWindowBackground = true
                window.standardWindowButton(.miniaturizeButton)?.isEnabled = false
                window.standardWindowButton(.zoomButton)?.isEnabled = false
                window.contentMinSize = NSSize(width: fixedWidth, height: 200)
                window.contentMaxSize = NSSize(width: fixedWidth, height: 900)
                window.initialFirstResponder = nil
                DispatchQueue.main.async {
                    window.makeFirstResponder(nil)
                }
            }

            if window.title != nextTitle {
                window.title = nextTitle
            }

            guard nextContentHeight > 0 else { return }
            let currentFrame = window.frame
            let titlebarInset = max(0, currentFrame.height - window.contentLayoutRect.height)
            let targetHeight = ceil(nextContentHeight + titlebarInset)

            if let last = coordinator.lastAppliedWindowHeight,
               abs(last - targetHeight) < 1,
               abs(currentFrame.height - targetHeight) < 1
            {
                return
            }

            let isInitial = !coordinator.hasAppliedInitialFrame || !window.isVisible
            coordinator.hasAppliedInitialFrame = true
            coordinator.lastAppliedWindowHeight = targetHeight

            var targetOriginY = currentFrame.maxY - targetHeight
            if let visibleFrame = window.screen?.visibleFrame {
                targetOriginY = max(visibleFrame.minY, targetOriginY)
            }
            let targetFrame = NSRect(
                x: currentFrame.origin.x,
                y: targetOriginY,
                width: fixedWidth,
                height: targetHeight
            )

            if isInitial || shouldReduceMotion {
                window.setFrame(targetFrame, display: true, animate: false)
            } else {
                NSAnimationContext.runAnimationGroup { ctx in
                    ctx.duration = 0.24
                    ctx.timingFunction = CAMediaTimingFunction(name: .easeInEaseOut)
                    window.animator().setFrame(targetFrame, display: true)
                }
            }
        }
    }

    final class Coordinator {
        var configuredWindowID: ObjectIdentifier?
        var hasAppliedInitialFrame = false
        var lastAppliedWindowHeight: CGFloat?
    }
}

// MARK: - Menu Bar Icon Renderer (HANDOFF §5)

enum MenuBarIconRenderer {
    /// Generates the menu bar `NSImage` for the given global status:
    /// - `.healthy`: monochrome template `WxMenuBarIcon` (19x16)
    /// - `.syncing`: monochrome template `arrow.triangle.2.circlepath` (non-rotating)
    /// - `.paused` / `.setup`: monochrome template `WxMenuBarIcon` at 50% opacity
    /// - `.offline` / `.authError` / `.serviceUnavailable`: non-template dynamic-appearance composite
    ///   matching light/dark menu bar with a 1.5pt transparent halo gap around the 11pt colored badge.
    static func image(
        for status: AppStatus,
        colorScheme: ColorScheme? = nil,
        contrast: ColorSchemeContrast? = nil
    ) -> NSImage {
        switch status {
        case .syncing:
            let config = NSImage.SymbolConfiguration(pointSize: 13.5, weight: .medium)
            if let sym = NSImage(systemSymbolName: "arrow.triangle.2.circlepath", accessibilityDescription: "正在同步")?
                .withSymbolConfiguration(config)
            {
                sym.isTemplate = true
                return sym
            }
            return baseTemplateIcon(alpha: 1.0)

        case .paused, .setup:
            return baseTemplateIcon(alpha: 0.5)

        case .healthy:
            return baseTemplateIcon(alpha: 1.0)

        case .offline:
            return badgedIcon(
                colorName: "WxOrangeFill",
                fallbackNormal: NSColor(srgbRed: 0xB3 / 255.0, green: 0x55 / 255.0, blue: 0, alpha: 1.0),
                fallbackHighContrast: NSColor(srgbRed: 0x8A / 255.0, green: 0x3D / 255.0, blue: 0, alpha: 1.0),
                symbol: "–",
                colorSchemeHint: colorScheme,
                contrastHint: contrast
            )

        case .authError, .serviceUnavailable:
            return badgedIcon(
                colorName: "WxRedFill",
                fallbackNormal: NSColor(srgbRed: 0xE0 / 255.0, green: 0x24 / 255.0, blue: 0x2B / 255.0, alpha: 1.0),
                fallbackHighContrast: NSColor(srgbRed: 0xB3 / 255.0, green: 0, blue: 0x1B / 255.0, alpha: 1.0),
                symbol: "!",
                colorSchemeHint: colorScheme,
                contrastHint: contrast
            )
        }
    }

    private static func loadBaseGlyph() -> NSImage? {
        if let named = NSImage(named: NSImage.Name("WxMenuBarIcon")) {
            return named
        }
        return NSImage(systemSymbolName: "icloud.and.arrow.up", accessibilityDescription: "WxDbSync")
    }

    private static func baseTemplateIcon(alpha: CGFloat) -> NSImage {
        let size = NSSize(width: 19, height: 16)
        let img = NSImage(size: size, flipped: false) { rect in
            guard let glyph = loadBaseGlyph() else { return false }
            glyph.draw(in: rect, from: .zero, operation: .sourceOver, fraction: alpha)
            return true
        }
        img.isTemplate = true
        return img
    }

    private static func badgedIcon(
        colorName: String,
        fallbackNormal: NSColor,
        fallbackHighContrast: NSColor,
        symbol: String,
        colorSchemeHint: ColorScheme?,
        contrastHint: ColorSchemeContrast?
    ) -> NSImage {
        let canvasSize = NSSize(width: 24, height: 18)
        let img = NSImage(size: canvasSize, flipped: false) { _ in
            let currentAppearance = NSAppearance.currentDrawing()
            let match = currentAppearance.bestMatch(from: [
                .accessibilityHighContrastDarkAqua,
                .accessibilityHighContrastVibrantDark,
                .accessibilityHighContrastAqua,
                .accessibilityHighContrastVibrantLight,
                .darkAqua,
                .vibrantDark,
                .aqua,
                .vibrantLight,
            ])
            let isDarkBar: Bool = switch match {
            case .darkAqua, .vibrantDark, .accessibilityHighContrastDarkAqua, .accessibilityHighContrastVibrantDark:
                true
            case .aqua, .vibrantLight, .accessibilityHighContrastAqua, .accessibilityHighContrastVibrantLight:
                false
            default:
                colorSchemeHint == .dark
            }
            let isHighContrast = contrastHint == .increased
                || match == .accessibilityHighContrastDarkAqua
                || match == .accessibilityHighContrastVibrantDark
                || match == .accessibilityHighContrastAqua
                || match == .accessibilityHighContrastVibrantLight
            let glyphColor = isDarkBar
                ? NSColor(white: 1.0, alpha: 0.92)
                : NSColor(white: 0.0, alpha: 0.88)

            // Draw tinted silhouette (19x16 aligned to standard menu bar vertical baseline)
            let glyphRect = NSRect(x: 0, y: 1, width: 19, height: 16)
            if let glyph = loadBaseGlyph() {
                let tinted = NSImage(size: glyphRect.size, flipped: false) { r in
                    glyph.draw(in: r, from: .zero, operation: .sourceOver, fraction: 1.0)
                    glyphColor.setFill()
                    r.fill(using: .sourceAtop)
                    return true
                }
                tinted.draw(in: glyphRect, from: .zero, operation: .sourceOver, fraction: 1.0)
            }

            // Cut 1.5pt transparent ring around the 11pt badge at bottom-right
            let badgeDiameter: CGFloat = 11
            let gap: CGFloat = 1.5
            let badgeRect = NSRect(
                x: canvasSize.width - badgeDiameter,
                y: 0,
                width: badgeDiameter,
                height: badgeDiameter
            )
            let cutoutRect = badgeRect.insetBy(dx: -gap, dy: -gap)
            NSGraphicsContext.saveGraphicsState()
            NSGraphicsContext.current?.compositingOperation = .copy
            NSColor.clear.setFill()
            NSBezierPath(ovalIn: cutoutRect).fill()
            NSGraphicsContext.restoreGraphicsState()

            // Resolve badge fill dynamically from Assets.xcassets (`WxOrangeFill` / `WxRedFill`)
            let badgeColor: NSColor
            if let catalogColor = NSColor(named: NSColor.Name(colorName)) {
                let targetAppearanceName: NSAppearance.Name = isHighContrast
                    ? (isDarkBar ? .accessibilityHighContrastDarkAqua : .accessibilityHighContrastAqua)
                    : (isDarkBar ? .darkAqua : .aqua)
                if let targetAppearance = NSAppearance(named: targetAppearanceName) {
                    var resolved = catalogColor
                    targetAppearance.performAsCurrentDrawingAppearance {
                        resolved = catalogColor.usingColorSpace(.sRGB) ?? catalogColor
                    }
                    badgeColor = resolved
                } else {
                    badgeColor = catalogColor
                }
            } else {
                badgeColor = isHighContrast ? fallbackHighContrast : fallbackNormal
            }
            badgeColor.setFill()
            NSBezierPath(ovalIn: badgeRect).fill()

            // Draw centered white symbol ('–' or '!')
            let attrs: [NSAttributedString.Key: Any] = [
                .font: NSFont.systemFont(ofSize: 9, weight: .heavy),
                .foregroundColor: NSColor.white,
            ]
            let attrStr = NSAttributedString(string: symbol, attributes: attrs)
            let strSize = attrStr.size()
            let drawOrigin = NSPoint(
                x: badgeRect.midX - strSize.width / 2,
                y: badgeRect.midY - strSize.height / 2 + 0.5
            )
            attrStr.draw(at: drawOrigin)
            return true
        }
        img.isTemplate = false
        return img
    }
}

// MARK: - Formatting Utilities (Exact Copy Alignment with HANDOFF.md & prototype.html)

enum Format {
    private static let timeHMSFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "HH:mm:ss"
        return f
    }()

    private static let timeHMFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "HH:mm"
        return f
    }()

    private static let timeHMSMillisFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "HH:mm:ss.SSS"
        return f
    }()

    private static let monthDayCNFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "M月d日"
        return f
    }()

    static func int(_ n: Int) -> String {
        NumberFormatter.localizedString(from: NSNumber(value: n), number: .decimal)
    }

    static func mibCompact(_ bytes: Int64) -> String {
        let usedMiB = Double(bytes) / (1024.0 * 1024.0)
        if usedMiB < 0.05 { return "0" }
        return String(format: "%.1f", usedMiB)
    }

    static func mibPair(usedBytes: Int64, maxBytes: Int64) -> String {
        let maxMiB = max(1, Int((Double(maxBytes) / (1024.0 * 1024.0)).rounded()))
        return "\(mibCompact(usedBytes)) / \(maxMiB) MiB"
    }

    static func mbDecimal(_ bytes: Int64) -> String {
        let mb = Double(bytes) / 1_000_000.0
        return String(format: "%.1f", max(0.0, mb))
    }

    static func hms(_ date: Date) -> String {
        timeHMSFormatter.string(from: date)
    }

    static func hm(_ date: Date) -> String {
        timeHMFormatter.string(from: date)
    }

    static func hmsMillis(_ date: Date) -> String {
        timeHMSMillisFormatter.string(from: date)
    }

    static func historyDayLabel(_ date: Date, now: Date = Date()) -> String {
        let cal = Calendar.current
        if cal.isDate(date, inSameDayAs: now) {
            return "今天"
        }
        if let yesterday = cal.date(byAdding: .day, value: -1, to: now),
           cal.isDate(date, inSameDayAs: yesterday)
        {
            return "昨天"
        }
        return monthDayCNFormatter.string(from: date)
    }

    static func shortRecentTime(_ date: Date, now: Date = Date()) -> String {
        let day = historyDayLabel(date, now: now)
        let hmStr = timeHMFormatter.string(from: date)
        return day == "今天" ? hmStr : "\(day) \(hmStr)"
    }

    static func relativeAgo(_ date: Date, now: Date = Date()) -> String {
        let secs = max(0, Int(now.timeIntervalSince(date)))
        if secs < 60 { return "刚刚" }
        if secs < 3600 { return "\(secs / 60) 分钟前" }
        if secs < 86400 { return "\(secs / 3600) 小时前" }
        return "\(secs / 86400) 天前"
    }

    static func span(seconds: Int) -> String {
        let s = max(0, seconds)
        if s < 60 {
            return "\(s) 秒"
        }
        let mins = s / 60
        let remSecs = s % 60
        if mins < 60 {
            return String(format: "%d 分 %02d 秒", mins, remSecs)
        }
        let hrs = mins / 60
        return String(format: "%d 小时 %02d 分", hrs, mins % 60)
    }

    static func span(since date: Date, now: Date = Date()) -> String {
        span(seconds: Int(now.timeIntervalSince(date)))
    }

    static func span(until target: Date, now: Date = Date()) -> String {
        span(seconds: Int(target.timeIntervalSince(now).rounded(.up)))
    }

    static func intervalLabel(_ seconds: Int) -> String {
        if seconds >= 60 && seconds % 60 == 0 {
            return "\(seconds / 60) 分钟"
        }
        return "\(seconds) 秒"
    }

    static func spillIntervalLabel(_ seconds: Int) -> String {
        if seconds == 60 { return "60 秒" }
        if seconds < 60 { return "\(seconds) 秒" }
        return "\(seconds / 60) 分钟"
    }

    static func durationSeconds(_ seconds: Double) -> String {
        String(format: "%.1f s", seconds)
    }

    static func abbreviateHomePath(_ path: String) -> String {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        if path.hasPrefix(home) {
            return "~" + path.dropFirst(home.count)
        }
        return path
    }

    static func wechatContainerDisplayPath(_ wechatDir: String) -> String {
        let trimmed = wechatDir.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "~/Library/Containers/…/xwechat_files" }
        let parent = URL(fileURLWithPath: trimmed).deletingLastPathComponent().path
        let abbrev = abbreviateHomePath(parent)
        if abbrev.contains("com.tencent.xinWeChat/Data/Documents/xwechat_files") {
            return "~/Library/Containers/…/xwechat_files"
        }
        return abbrev
    }
}
