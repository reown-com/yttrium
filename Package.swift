// swift-tools-version:5.10
import PackageDescription
import Foundation

// YttriumUtils is not part of the published package: SPM downloads every
// binary target of a package, even for consumers that only use Yttrium.
// Its binary, checksum and Swift bindings (YttriumUtils.swift) are attached
// to each GitHub release instead. For local development,
// scripts/set-up-local-swift-package.sh writes a manifest that includes it.

let useLocalRustXcframework = ProcessInfo.processInfo.environment["USE_LOCAL_RUST_XCFRAMEWORK"] == "1"

let yttriumXcframeworkTarget: Target = useLocalRustXcframework ?
    .binaryTarget(
        name: "YttriumXCFramework",
        path: "target/ios/libyttrium.xcframework"
    ) :
    .binaryTarget(
        name: "YttriumXCFramework",
        url: "https://github.com/reown-com/yttrium/releases/download/0.10.61/libyttrium.xcframework.zip",
        checksum: "dc8ee86546758d14c9f4374b9e37c2c3d3a7df4c26699c219e7ad606e1f52c30"
    )

let package = Package(
    name: "Yttrium",
    platforms: [
        .iOS(.v13), .macOS(.v11)
    ],
    products: [
        .library(
            name: "Yttrium",
            targets: ["Yttrium"]
        ),
    ],
    targets: [
        yttriumXcframeworkTarget,
        .target(
            name: "Yttrium",
            dependencies: ["YttriumXCFramework"],
            path: "platforms/swift/Sources/Yttrium",
            publicHeadersPath: ".",
            cSettings: [
                .headerSearchPath(".")
            ]
        ),
    ]
)
