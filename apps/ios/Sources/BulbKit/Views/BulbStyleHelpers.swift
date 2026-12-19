import SwiftUI

#if os(iOS)
import UIKit
#endif

enum BulbHaptics {
    @MainActor
    static func tap() {
        #if os(iOS)
        let gen = UIImpactFeedbackGenerator(style: .light)
        gen.impactOccurred()
        #endif
    }

    @MainActor
    static func medium() {
        #if os(iOS)
        let gen = UIImpactFeedbackGenerator(style: .medium)
        gen.impactOccurred()
        #endif
    }

    @MainActor
    static func success() {
        #if os(iOS)
        let gen = UINotificationFeedbackGenerator()
        gen.notificationOccurred(.success)
        #endif
    }
}

/// Shared theme colors and subtle hairline divider for the unified single-pane layout.
enum BulbTheme {
    static let surface = Color(red: 0.094, green: 0.106, blue: 0.129)
    static let surfaceSubtle = Color(red: 0.125, green: 0.141, blue: 0.173)
    static let border = Color(red: 0.165, green: 0.184, blue: 0.227)
    static let divider = Color.white.opacity(0.07)
}

struct BulbDivider: View {
    var inset: CGFloat = 0

    var body: some View {
        Rectangle()
            .fill(BulbTheme.divider)
            .frame(height: 1)
            .padding(.horizontal, inset)
    }
}
