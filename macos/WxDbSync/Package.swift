// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "WxDbSync",
    platforms: [
        .macOS(.v26),
    ],
    products: [
        .library(
            name: "WxDbSyncCore",
            targets: ["WxDbSyncCore"]
        ),
    ],
    targets: [
        .target(
            name: "WxDbSyncCore",
            path: "Sources",
            exclude: ["WxDbSyncApp.swift"]
        ),
        .testTarget(
            name: "WxDbSyncTests",
            dependencies: ["WxDbSyncCore"],
            path: "Tests/WxDbSyncTests"
        ),
    ]
)
