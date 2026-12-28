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

    @MainActor
    func testLastWakeMethodConfirmation() {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()
        XCTAssertTrue(app.buttons["Porch Left"].waitForExistence(timeout: 8))
        app.buttons["Timer"].tap()

        let timer = app.buttons["15m"]
        let buttonWake = app.switches["Button wake"]
        let bluetooth = app.buttons["Bluetooth wake"]
        let alert = app.alerts["Turn off the last wake method?"]

        func checkSettings(button: Bool, interval: String) {
            XCTAssertEqual(buttonWake.value as? String, button ? "1" : "0")
            XCTAssertEqual(bluetooth.value as? String, interval)
            XCTAssertTrue(timer.isSelected)
        }

        timer.tap()
        XCTAssertTrue(timer.wait(for: \.isSelected, toEqual: true, timeout: 5))
        checkSettings(button: true, interval: "30 sec (default)")
        bluetooth.tap()
        app.collectionViews.buttons["Off"].tap()
        checkSettings(button: true, interval: "Off")

        buttonWake.switches.element.tap()
        XCTAssertTrue(alert.waitForExistence(timeout: 5))
        alert.buttons["Cancel"].tap()
        XCTAssertTrue(alert.waitForNonExistence(timeout: 5))
        checkSettings(button: true, interval: "Off")

        buttonWake.switches.element.tap()
        XCTAssertTrue(alert.waitForExistence(timeout: 5))
        alert.buttons["Turn Off"].tap()
        XCTAssertTrue(alert.waitForNonExistence(timeout: 5))
        app.buttons["Close"].tap()
        app.buttons["Timer"].tap()
        checkSettings(button: false, interval: "Off")

        buttonWake.switches.element.tap()
        checkSettings(button: true, interval: "Off")
    }
}
