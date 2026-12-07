import SwiftUI

struct GamepadStatusList: View {
    let statuses: [GamepadStatus]
    var onEmulation: ((Int, GamepadEmulation) -> Void)? = nil
    var emptyMessage = "Pair a controller with this device to see it here."

    var body: some View {
        if statuses.isEmpty {
            VStack(alignment: .leading, spacing: 4) {
                Text("No controller paired")
                    .font(.subheadline.weight(.medium))
                Text(emptyMessage)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 4)
        } else {
            VStack(spacing: 0) {
                ForEach(statuses) { status in
                    GamepadStatusRow(status: status) { emulation in
                        onEmulation?(status.slot, emulation)
                    }
                    if status.id != statuses.last?.id {
                        Divider()
                            .overlay(.white.opacity(0.06))
                            .padding(.leading, 14)
                    }
                }
            }
            .glass(in: RoundedRectangle(cornerRadius: 22, style: .continuous), interactive: false)
        }
    }
}

struct GamepadStatusRow: View {
    let status: GamepadStatus
    let onEmulation: (GamepadEmulation) -> Void

    var body: some View {
        HStack {
            VStack(alignment: .leading, spacing: 3) {
                Text(status.recognition)
                    .font(.subheadline.weight(.semibold))
                    .lineLimit(1)
                Text("Player \(status.slot) · Maps to \(status.hostDevice)")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                if !status.capabilities.isEmpty {
                    Text(status.capabilities.joined(separator: " · "))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                }
            }
            .accessibilityElement(children: .combine)
            .accessibilityLabel("\(status.recognition), player \(status.slot), maps to \(status.hostDevice), \(status.batteryLabel)")
            Spacer(minLength: 8)
            Menu {
                ForEach([GamepadEmulation.auto, .dualSense, .dualShock4, .xbox360], id: \.self) { emulation in
                    Button(emulationLabel(emulation)) { onEmulation(emulation) }
                }
            } label: {
                Text(emulationLabel(status.emulation))
                    .font(.caption.weight(.medium))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 5)
                    .background(.white.opacity(0.08), in: Capsule())
            }
            .menuIndicator(.hidden)
            .accessibilityLabel("Controller emulation")
            .accessibilityValue(emulationLabel(status.emulation))
            if let shortBatteryLabel {
                Label(shortBatteryLabel, systemImage: batteryIcon)
                    .font(.caption)
                    .foregroundStyle(batteryColor)
                    .labelStyle(.titleAndIcon)
                    .accessibilityHidden(true)
            }
        }
        .padding(.horizontal, 14)
        .frame(minHeight: 54)
    }

    private func emulationLabel(_ emulation: GamepadEmulation) -> String {
        switch emulation {
        case .auto: return "Auto"
        case .dualSense: return "DualSense"
        case .dualShock4: return "DualShock 4"
        case .xbox360: return "Xbox 360"
        }
    }

    private var shortBatteryLabel: String? {
        guard status.batteryPercent != nil || status.batteryState == "charging" else { return nil }
        return status.batteryLabel.replacingOccurrences(of: "Battery ", with: "")
    }

    private var batteryIcon: String {
        guard let percent = status.batteryPercent else { return "battery.0percent" }
        if status.batteryState == "charging" { return "battery.100percent.bolt" }
        switch percent {
        case 75...100: return "battery.100percent"
        case 50..<75: return "battery.75percent"
        case 25..<50: return "battery.50percent"
        default: return "battery.25percent"
        }
    }

    private var batteryColor: Color {
        guard let percent = status.batteryPercent else { return .secondary }
        if status.batteryState == "charging" { return .green }
        return percent <= 20 ? .red : .secondary
    }
}

struct GamepadSheet: View {
    let statuses: [GamepadStatus]
    var notice: String? = nil
    var onEmulation: ((Int, GamepadEmulation) -> Void)? = nil
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    if let notice {
                        Text(notice)
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    GamepadStatusList(statuses: statuses, onEmulation: onEmulation)
                }
                .padding(20)
            }
            .navigationTitle("Controllers")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Done") {
                        NanoHaptics.selection()
                        dismiss()
                    }
                }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }
}
