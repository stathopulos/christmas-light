import XCTest

final class VirtualBulbTests: XCTestCase {
    @MainActor
    func testIndependentSleepTimersAndPower() {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()

        func button(_ label: String) -> XCUIElement {
            let element = app.buttons[label]
            XCTAssertTrue(element.exists || element.waitForExistence(timeout: 8), "Missing button \(label)")
            return element
        }

        func checkTimer(on bulb: String, expected: String, changeTo newValue: String? = nil) {
            _ = button(bulb)
            button("Timer").tap()
            XCTAssertTrue(button(expected).isSelected, "Expected \(expected) on \(bulb)")
            if let newValue {
                let option = button(newValue)
                option.tap()
                XCTAssertTrue(option.wait(for: \.isSelected, toEqual: true, timeout: 5))
            }
            button("Close").tap()
        }

        func switchBulb(from current: String, to next: String) {
            button(current).tap()
            button(next).tap()
        }

        checkTimer(on: "Porch Left", expected: "Off", changeTo: "15m")
        switchBulb(from: "Porch Left", to: "Tree Top")
        checkTimer(on: "Tree Top", expected: "Off", changeTo: "30m")
        switchBulb(from: "Tree Top", to: "Porch Left")
        checkTimer(on: "Porch Left", expected: "15m")
        switchBulb(from: "Porch Left", to: "Tree Top")
        checkTimer(on: "Tree Top", expected: "30m")

        button("Turn off").tap()
        button("Turn on").tap()
        _ = button("Turn off")
    }
}
