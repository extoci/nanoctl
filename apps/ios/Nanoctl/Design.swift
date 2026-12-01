import SwiftUI
import UIKit

enum NanoTheme {
    static let accent = Color(red: 0.34, green: 0.68, blue: 1.0)
    static let success = Color(red: 0.24, green: 0.86, blue: 0.54)
    static let warning = Color(red: 1.0, green: 0.66, blue: 0.24)
}

enum NanoHaptics {
    static func selection() {
        UISelectionFeedbackGenerator().selectionChanged()
    }

    static func impact(_ style: UIImpactFeedbackGenerator.FeedbackStyle = .light) {
        UIImpactFeedbackGenerator(style: style).impactOccurred()
    }

    static func notify(_ type: UINotificationFeedbackGenerator.FeedbackType) {
        UINotificationFeedbackGenerator().notificationOccurred(type)
    }
}

/// Consistent physical press feedback for custom glass controls. Native glass
/// buttons already compress themselves; this is for rows and icon-only shells.
struct NanoPressButtonStyle: ButtonStyle {
    var scale: CGFloat = 0.965

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .scaleEffect(configuration.isPressed ? scale : 1)
            .opacity(configuration.isPressed ? 0.76 : 1)
            .animation(.spring(response: 0.22, dampingFraction: 0.68), value: configuration.isPressed)
    }
}

struct NanoSectionHeader: View {
    let title: String
    var trailing: String?

    init(_ title: String, trailing: String? = nil) {
        self.title = title
        self.trailing = trailing
    }

    var body: some View {
        HStack(alignment: .firstTextBaseline) {
            Text(title)
                .font(.footnote.weight(.semibold))
                .foregroundStyle(.secondary)
                .textCase(nil)
            if let trailing {
                Spacer()
                Text(trailing)
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(.tertiary)
            }
        }
        .padding(.horizontal, 10)
    }
}

struct ConnectBackdrop: View {
    var body: some View {
        Color.black.ignoresSafeArea()
    }
}

enum ToastTone: Equatable {
    case info
    case success
    case warning

    var symbolName: String {
        switch self {
        case .info: return "info.circle.fill"
        case .success: return "checkmark.circle.fill"
        case .warning: return "exclamationmark.triangle.fill"
        }
    }

    var color: Color {
        switch self {
        case .info: return NanoTheme.accent
        case .success: return NanoTheme.success
        case .warning: return NanoTheme.warning
        }
    }
}

struct ToastMessage: Equatable {
    let text: String
    let tone: ToastTone

    init(_ text: String, tone: ToastTone = .info) {
        self.text = text
        self.tone = tone
    }
}

struct NanoToast: View {
    let toast: ToastMessage

    var body: some View {
        HStack(spacing: 9) {
            Image(systemName: toast.tone.symbolName)
                .font(.system(size: 14, weight: .semibold))
                .foregroundStyle(toast.tone.color)
            Text(toast.text)
                .font(.callout.weight(.medium))
                .multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(.horizontal, 17)
        .padding(.vertical, 12)
        .glass(in: Capsule(), interactive: false)
        .shadow(color: .black.opacity(0.28), radius: 18, y: 8)
        .accessibilityElement(children: .combine)
        .accessibilityLabel(toast.text)
    }
}
