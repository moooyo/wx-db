import AppKit
import SwiftUI

/// Design tokens aligned with macOS 26 / 27 Liquid Glass HIG:
/// - Prefer semantic system colors & vibrancy (`.primary`, `.secondary`, `.accentColor`, `.background.secondary`)
///   so text over Liquid Glass, Increase Contrast, Reduce Transparency, and user Accent Color work natively.
/// - Keep high-contrast WCAG-checked fills (`*Fill`, `*Text`) strictly for status emblems, badges, and pills.
enum DS {
    private static func dynamic(
        light: (CGFloat, CGFloat, CGFloat, CGFloat),
        dark: (CGFloat, CGFloat, CGFloat, CGFloat)
    ) -> Color {
        Color(nsColor: NSColor(name: nil) { appearance in
            let isDark = appearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua
            let c = isDark ? dark : light
            return NSColor(srgbRed: c.0, green: c.1, blue: c.2, alpha: c.3)
        })
    }

    private static func hex(_ rgb: UInt32, alpha: CGFloat = 1.0) -> (CGFloat, CGFloat, CGFloat, CGFloat) {
        (
            CGFloat((rgb >> 16) & 0xFF) / 255.0,
            CGFloat((rgb >> 8) & 0xFF) / 255.0,
            CGFloat(rgb & 0xFF) / 255.0,
            alpha
        )
    }

    // MARK: - Semantic Accent & Primary Action

    static let accent = Color.accentColor
    static let accentText = dynamic(light: hex(0x0068D6), dark: hex(0x5AB4FF))
    static let accentTint = dynamic(light: hex(0x0088FF, alpha: 0.12), dark: hex(0x0091FF, alpha: 0.20))
    static let action = Color(nsColor: NSColor(srgbRed: 0.0, green: 0x71 / 255.0, blue: 0xE3 / 255.0, alpha: 1.0))

    // MARK: - Semantic Status Colors (Accessible ≥4.5:1 Text, ≥3:1 Icon Fills)

    static let green = Color.green
    static let greenText = dynamic(light: hex(0x1A7F37), dark: hex(0x4CDB72))
    static let greenTint = dynamic(light: hex(0x34C759, alpha: 0.13), dark: hex(0x30D158, alpha: 0.15))
    static let greenFill = Color(nsColor: NSColor(srgbRed: 0x24 / 255.0, green: 0xA1 / 255.0, blue: 0x48 / 255.0, alpha: 1.0))

    static let orange = Color.orange
    static let orangeText = dynamic(light: hex(0xA64B00), dark: hex(0xFFA552))
    static let orangeTint = dynamic(light: hex(0xFF8D28, alpha: 0.14), dark: hex(0xFF9230, alpha: 0.16))
    static let orangeFill = Color(nsColor: NSColor(srgbRed: 0xB3 / 255.0, green: 0x55 / 255.0, blue: 0.0, alpha: 1.0))

    static let red = Color.red
    static let redText = dynamic(light: hex(0xC8001A), dark: hex(0xFF7275))
    static let redTint = dynamic(light: hex(0xFF383C, alpha: 0.10), dark: hex(0xFF4245, alpha: 0.15))
    static let redFill = Color(nsColor: NSColor(srgbRed: 0xE0 / 255.0, green: 0x24 / 255.0, blue: 0x2B / 255.0, alpha: 1.0))

    // MARK: - System Semantic Surfaces & Separators

    static let tertiaryLabel = Color(nsColor: .tertiaryLabelColor)
    static let separator = Color(nsColor: .separatorColor)
    static let windowBackground = Color(nsColor: .windowBackgroundColor)
    static let sunken = Color(nsColor: .quaternarySystemFill)
    static let track = Color(nsColor: .tertiarySystemFill)

    // MARK: - Spacing & Corner Radii (4pt Grid, Concentric Hierarchy)

    static let contentInsetH: CGFloat = 32
    static let contentTop: CGFloat = 36
    static let headerToCards: CGFloat = 36
    static let cardGap: CGFloat = 20
    static let cardPaddingV: CGFloat = 16
    static let cardPaddingH: CGFloat = 18
    static let cardRadius: CGFloat = 16
    static let onboardingCardRadius: CGFloat = 14
}

// MARK: - Solid Content Card (Content Layer — Strictly Opaque, Concentric Container)

struct ContentCard<Content: View>: View {
    var paddingV: CGFloat = DS.cardPaddingV
    var paddingH: CGFloat = DS.cardPaddingH
    var cornerRadius: CGFloat = DS.cardRadius
    var fillHeight: Bool = false
    @Environment(\.colorSchemeContrast) private var contrast
    @ViewBuilder let content: () -> Content

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
        content()
            .padding(.vertical, paddingV)
            .padding(.horizontal, paddingH)
            .frame(maxWidth: .infinity, maxHeight: fillHeight ? .infinity : nil, alignment: .topLeading)
            .background(.background.secondary, in: shape)
            .overlay(
                shape.strokeBorder(
                    DS.separator.opacity(contrast == .increased ? 1.0 : 0.65),
                    lineWidth: contrast == .increased ? 1.25 : 0.75
                )
            )
            .containerShape(shape)
    }
}

// MARK: - Status Orb (52pt Hero / 36pt Popover)

struct StatusOrb: View {
    let icon: String
    let fill: Color
    let ring: Color
    let shadowColor: Color
    var size: CGFloat = 52
    var iconSize: CGFloat = 24
    var showHalo: Bool = true

    var body: some View {
        ZStack {
            if showHalo {
                Circle()
                    .fill(ring)
                    .frame(width: size + 12, height: size + 12)
            }
            Circle()
                .fill(fill)
                .frame(width: size, height: size)
                .shadow(color: shadowColor.opacity(0.28), radius: 8, x: 0, y: 4)
            Image(systemName: icon)
                .font(.system(size: iconSize, weight: .semibold))
                .foregroundStyle(.white)
        }
        .frame(width: size, height: size)
        .accessibilityHidden(true)
    }
}

// MARK: - Status Pill

struct StatusPill: View {
    let text: String
    let dotColor: Color
    let textColor: Color
    let background: Color

    var body: some View {
        HStack(spacing: 6) {
            Circle()
                .fill(dotColor)
                .frame(width: 6, height: 6)
            Text(text)
                .font(.callout.weight(.semibold))
                .foregroundStyle(textColor)
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 3)
        .background(background, in: Capsule())
    }
}

// MARK: - Small Circular Check / Error Badge (18pt / 20pt / 22pt)

struct ResultCircleBadge: View {
    let success: Bool
    var size: CGFloat = 18

    var body: some View {
        ZStack {
            Circle()
                .fill(success ? DS.greenFill : DS.redFill)
                .frame(width: size, height: size)
            Image(systemName: success ? "checkmark" : "xmark")
                .font(.system(size: size * 0.56, weight: .bold))
                .foregroundStyle(.white)
        }
        .accessibilityLabel(success ? "成功" : "失败")
    }
}

// MARK: - Trigger Tag Pill

struct TriggerTag: View {
    let trigger: SyncTrigger

    var body: some View {
        let isManual = trigger == .manual
        Text(trigger.rawValue)
            .font(.callout)
            .foregroundStyle(isManual ? DS.accentText : .secondary)
            .padding(.horizontal, 8)
            .padding(.vertical, 2)
            .background(
                isManual ? DS.accentTint : DS.sunken,
                in: RoundedRectangle(cornerRadius: 6, style: .continuous)
            )
    }
}

// MARK: - Horizontal Progress Track Bar

struct ProgressTrackBar: View {
    let fraction: Double?
    let tint: Color
    var height: CGFloat = 6
    var accessibilityLabelText: String = "进度"
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        Group {
            if let fraction {
                let clamped = min(1.0, max(0.0, fraction))
                GeometryReader { geo in
                    let fillWidth = clamped > 0 ? max(height, geo.size.width * clamped) : 0
                    ZStack(alignment: .leading) {
                        Capsule()
                            .fill(DS.track)
                        Capsule()
                            .fill(tint)
                            .frame(width: fillWidth)
                    }
                }
                .accessibilityLabel(accessibilityLabelText)
                .accessibilityValue("\(Int((clamped * 100).rounded()))%")
            } else {
                IndeterminateProgressBar(tint: tint, height: height, reduceMotion: reduceMotion)
                    .accessibilityLabel(accessibilityLabelText)
                    .accessibilityValue("进行中")
            }
        }
        .frame(height: height)
    }
}

private struct IndeterminateProgressBar: View {
    let tint: Color
    let height: CGFloat
    let reduceMotion: Bool
    @State private var phase: CGFloat = 0.0

    var body: some View {
        GeometryReader { geo in
            let segWidth = max(height * 4, geo.size.width * 0.34)
            ZStack(alignment: .leading) {
                Capsule()
                    .fill(DS.track)
                Capsule()
                    .fill(tint)
                    .frame(width: segWidth)
                    .offset(x: reduceMotion ? (geo.size.width - segWidth) * 0.5 : phase * (geo.size.width - segWidth))
            }
            .clipShape(Capsule())
            .onAppear {
                guard !reduceMotion else { return }
                phase = 0.0
                withAnimation(.easeInOut(duration: 1.25).repeatForever(autoreverses: true)) {
                    phase = 1.0
                }
            }
        }
    }
}

// MARK: - App Logo View (Automatic Light / Dark Asset)

struct AppLogoView: View {
    let size: CGFloat
    var dropShadow: Bool = false
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        Group {
            if let img = Self.loadLogoImage(isDark: colorScheme == .dark) {
                Image(nsImage: img)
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
        .shadow(
            color: dropShadow
                ? (colorScheme == .dark ? Color.black.opacity(0.45) : Color(red: 8 / 255, green: 140 / 255, blue: 80 / 255).opacity(0.28))
                : .clear,
            radius: dropShadow ? 6 : 0,
            x: 0,
            y: dropShadow ? 4 : 0
        )
    }

    private static func loadLogoImage(isDark: Bool) -> NSImage? {
        if let named = NSImage(named: "AppLogo") {
            return named
        }
        let fileName = isDark ? "AppIcon-Dark-1024" : "AppIcon-Light-1024"
        if let url = Bundle.main.url(forResource: fileName, withExtension: "png") {
            return NSImage(contentsOf: url)
        }
        return nil
    }
}

// MARK: - Menu Bar Icon Composer (Template + Colored Badge Dot)

enum MenuBarIconRenderer {
    enum BadgeKind {
        case none
        case orange
        case red
    }

    static func templateImage() -> NSImage? {
        if let img = NSImage(named: "MenuBarIconTemplate") {
            img.isTemplate = true
            img.size = NSSize(width: 19, height: 16)
            return img
        }
        if let url = Bundle.main.url(forResource: "MenuBarIconTemplate", withExtension: "png"),
           let img = NSImage(contentsOf: url)
        {
            img.isTemplate = true
            img.size = NSSize(width: 19, height: 16)
            return img
        }
        return nil
    }

    static func renderedIcon(badge: BadgeKind, dimmed: Bool, isDarkMenuBar: Bool) -> NSImage {
        guard let base = templateImage() else {
            let fallback = NSImage(systemSymbolName: "icloud.and.arrow.up", accessibilityDescription: "WxDbSync") ?? NSImage()
            fallback.isTemplate = true
            return fallback
        }
        if badge == .none && !dimmed {
            return base
        }

        let canvasSize = NSSize(width: 22, height: 18)
        let img = NSImage(size: canvasSize, flipped: false) { _ in
            let glyphRect = NSRect(x: 0.5, y: 1.0, width: 19, height: 16)
            let glyphTint: NSColor = isDarkMenuBar
                ? NSColor.white.withAlphaComponent(dimmed ? 0.45 : 0.94)
                : NSColor.black.withAlphaComponent(dimmed ? 0.42 : 0.86)

            if let cgBase = base.cgImage(forProposedRect: nil, context: nil, hints: nil),
               let ctx = NSGraphicsContext.current?.cgContext
            {
                ctx.saveGState()
                ctx.clip(to: glyphRect, mask: cgBase)
                ctx.setFillColor(glyphTint.cgColor)
                ctx.fill(glyphRect)
                ctx.restoreGState()

                if badge != .none {
                    let dotDiameter: CGFloat = 7.0
                    let haloWidth: CGFloat = 1.5
                    let dotRect = NSRect(
                        x: canvasSize.width - dotDiameter - 0.5,
                        y: 0.5,
                        width: dotDiameter,
                        height: dotDiameter
                    )
                    let haloRect = dotRect.insetBy(dx: -haloWidth, dy: -haloWidth)

                    ctx.saveGState()
                    ctx.setBlendMode(.clear)
                    ctx.fillEllipse(in: haloRect)
                    ctx.restoreGState()

                    let dotColor: NSColor = switch badge {
                    case .orange:
                        isDarkMenuBar
                            ? NSColor(srgbRed: 1.0, green: 0x92 / 255.0, blue: 0x30 / 255.0, alpha: 1.0)
                            : NSColor(srgbRed: 1.0, green: 0x8D / 255.0, blue: 0x28 / 255.0, alpha: 1.0)
                    case .red:
                        isDarkMenuBar
                            ? NSColor(srgbRed: 1.0, green: 0x42 / 255.0, blue: 0x45 / 255.0, alpha: 1.0)
                            : NSColor(srgbRed: 1.0, green: 0x38 / 255.0, blue: 0x3C / 255.0, alpha: 1.0)
                    case .none:
                        .clear
                    }
                    ctx.setFillColor(dotColor.cgColor)
                    ctx.fillEllipse(in: dotRect)
                }
            }
            return true
        }
        img.isTemplate = false
        return img
    }
}

// MARK: - Formatting Utilities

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

    private static let monthDayTimeFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "MM-dd HH:mm:ss"
        return f
    }()

    static func int(_ n: Int) -> String {
        NumberFormatter.localizedString(from: NSNumber(value: n), number: .decimal)
    }

    static func bytes(_ bytes: Int64) -> String {
        let formatter = ByteCountFormatter()
        formatter.allowedUnits = [.useBytes, .useKB, .useMB, .useGB]
        formatter.countStyle = .file
        return formatter.string(fromByteCount: bytes)
    }

    static func mibPair(usedBytes: Int64, maxBytes: Int64) -> String {
        let usedMiB = Double(usedBytes) / (1024.0 * 1024.0)
        let maxMiB = max(1, Int((Double(maxBytes) / (1024.0 * 1024.0)).rounded()))
        return String(format: "%.1f / %d MiB", usedMiB, maxMiB)
    }

    static func mibValue(_ bytes: Int64) -> String {
        let usedMiB = Double(bytes) / (1024.0 * 1024.0)
        return String(format: "%.1f", usedMiB)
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

    static func relativeDayTime(_ date: Date, now: Date = Date()) -> String {
        let cal = Calendar.current
        if cal.isDate(date, inSameDayAs: now) {
            return "今天 \(timeHMSFormatter.string(from: date))"
        }
        if let yesterday = cal.date(byAdding: .day, value: -1, to: now),
           cal.isDate(date, inSameDayAs: yesterday)
        {
            return "昨天 \(timeHMSFormatter.string(from: date))"
        }
        return monthDayTimeFormatter.string(from: date)
    }

    static func relativeAgo(_ date: Date, now: Date = Date()) -> String {
        let secs = max(0, Int(now.timeIntervalSince(date)))
        if secs < 45 { return "刚刚" }
        if secs < 3600 { return "\(secs / 60) 分钟前" }
        if secs < 86400 { return "\(secs / 3600) 小时前" }
        return "\(secs / 86400) 天前"
    }

    static func refreshAgo(_ date: Date?, now: Date = Date()) -> String {
        guard let date else { return "尚未刷新" }
        let secs = max(0, Int(now.timeIntervalSince(date)))
        if secs < 45 { return "刚刚刷新" }
        if secs < 3600 { return "\(secs / 60) 分钟前刷新" }
        return "\(secs / 3600) 小时前刷新"
    }

    static func countdownMMSS(until target: Date, now: Date = Date()) -> String {
        let remaining = max(0, Int(target.timeIntervalSince(now).rounded(.up)))
        let mins = remaining / 60
        let secs = remaining % 60
        return String(format: "%02d:%02d", mins, secs)
    }

    static func offlineDuration(since date: Date, now: Date = Date()) -> String {
        let total = max(0, Int(now.timeIntervalSince(date)))
        if total < 60 { return "\(total) 秒" }
        let mins = total / 60
        let secs = total % 60
        if mins < 60 {
            return "\(mins) 分 \(secs) 秒"
        }
        let hrs = mins / 60
        return "\(hrs) 小时 \(mins % 60) 分"
    }

    static func offlineShortMinutes(since date: Date, now: Date = Date()) -> String {
        let total = max(0, Int(now.timeIntervalSince(date)))
        if total < 60 { return "\(total) 秒" }
        if total < 3600 { return "\(total / 60) 分钟" }
        return "\(total / 3600) 小时"
    }

    static func intervalLabel(_ seconds: Int) -> String {
        if seconds >= 60 && seconds % 60 == 0 {
            return "\(seconds / 60) 分钟"
        }
        return "\(seconds) 秒"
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
}
