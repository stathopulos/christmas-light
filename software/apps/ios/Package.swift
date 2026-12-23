// swift-tools-version: 5.10
import PackageDescription

let package = Package(
    name: "BulbKit",
    platforms: [
        .iOS(.v17),
        .macOS(.v14),
    ],
    products: [
        .library(
            name: "BulbKit",
            targets: ["BulbKit"]
        ),
    ],
    targets: [
        .binaryTarget(
            name: "BulbFFI",
            path: "Frameworks/BulbFFI.xcframework"
        ),
        .target(
            name: "BulbKit",
            dependencies: ["BulbFFI"],
            path: "Sources/BulbKit"
        ),
        .testTarget(
            name: "BulbKitTests",
            dependencies: ["BulbKit"],
            path: "Tests/BulbKitTests"
        ),
    ]
)
