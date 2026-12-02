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
        url: "https://github.com/reown-com/yttrium/releases/download/0.10.59/libyttrium.xcframework.zip",
        checksum: "6a3da4b1ab86bd94b24abb3d5a9624b55c441f3e7c31acbcc9420c85e505e20c"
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
