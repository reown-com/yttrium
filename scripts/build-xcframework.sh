#!/usr/bin/env zsh

set -e
set -u

PACKAGE_NAME="yttrium"
FEATURES="ios,pay"
# CI overrides: XCFRAMEWORK_PROFILE selects a cargo profile, and
# XCFRAMEWORK_DEVICE_ONLY=1 skips the simulator slices.
PROFILE="${XCFRAMEWORK_PROFILE:-xcframework-release}"
DEVICE_ONLY="${XCFRAMEWORK_DEVICE_ONLY:-0}"
# Pinned nightly: allocative 0.3.4 (via sui-sdk -> starlark) fails to compile
# on newer nightlies where `!` and `Infallible` impls conflict (E0119).
# Remove the pin once starlark/allocative ship a fix.
NIGHTLY_TOOLCHAIN="nightly-2026-02-03"
fat_simulator_lib_dir="target/ios-simulator-fat/$PROFILE"
swift_package_dir="platforms/swift/Sources/Yttrium"

build_rust_libraries() {
  #### Building for aarch64-apple-ios (Physical Devices) ####
  echo "Building for aarch64-apple-ios..."

  # Set environment variables
  export CC_aarch64_apple_ios="$(xcrun --sdk iphoneos --find clang)"
  export AR_aarch64_apple_ios="$(xcrun --sdk iphoneos --find ar)"
  export CARGO_TARGET_AARCH64_APPLE_IOS_LINKER="$CC_aarch64_apple_ios"
  # Ensure all C/C++ code built by cc crate uses a consistent min iOS version
  export IPHONEOS_DEPLOYMENT_TARGET="13.0"
  export CFLAGS_aarch64_apple_ios="-miphoneos-version-min=13.0"
  # Use panic=immediate-abort via RUSTFLAGS to completely eliminate panic handling code
  export RUSTFLAGS="-C linker=$CC_aarch64_apple_ios -C link-arg=-miphoneos-version-min=13.0 -Zunstable-options -Cpanic=immediate-abort -Zlocation-detail=none"

  # Build with nightly and -Z build-std to eliminate rust_eh_personality symbols
  cargo +$NIGHTLY_TOOLCHAIN build \
    --lib --profile=$PROFILE \
    -Z build-std=std,panic_abort \
    -Z build-std-features=optimize_for_size \
    -Z unstable-options \
    --no-default-features \
    --features=$FEATURES \
    --target aarch64-apple-ios \
    -p yttrium

  # Unset environment variables
  unset CC_aarch64_apple_ios
  unset AR_aarch64_apple_ios
  unset CARGO_TARGET_AARCH64_APPLE_IOS_LINKER
  unset IPHONEOS_DEPLOYMENT_TARGET
  unset CFLAGS_aarch64_apple_ios
  unset RUSTFLAGS

  if [ "$DEVICE_ONLY" = "1" ]; then
    return
  fi

  #### Building for x86_64-apple-ios (Simulator on Intel Macs) ####
  echo "Building for x86_64-apple-ios..."

  # Set environment variables
  export CC_x86_64_apple_ios="$(xcrun --sdk iphonesimulator --find clang)"
  export AR_x86_64_apple_ios="$(xcrun --sdk iphonesimulator --find ar)"
  export CARGO_TARGET_X86_64_APPLE_IOS_LINKER="$CC_x86_64_apple_ios"
  # Ensure all C/C++ code built by cc crate uses a consistent min iOS Simulator version
  export IPHONEOS_DEPLOYMENT_TARGET="13.0"
  export CFLAGS_x86_64_apple_ios="-mios-simulator-version-min=13.0"
  # Use panic=immediate-abort via RUSTFLAGS to completely eliminate panic handling code
  export RUSTFLAGS="-C linker=$CC_x86_64_apple_ios -C link-arg=-mios-simulator-version-min=13.0 -Zunstable-options -Cpanic=immediate-abort -Zlocation-detail=none"

  # Build with nightly and -Z build-std to eliminate rust_eh_personality symbols
  cargo +$NIGHTLY_TOOLCHAIN build \
    --lib --profile=$PROFILE \
    -Z build-std=std,panic_abort \
    -Z build-std-features=optimize_for_size \
    -Z unstable-options \
    --no-default-features \
    --features=$FEATURES \
    --target x86_64-apple-ios \
    -p yttrium

  # Unset environment variables
  unset CC_x86_64_apple_ios
  unset AR_x86_64_apple_ios
  unset CARGO_TARGET_X86_64_APPLE_IOS_LINKER
  unset IPHONEOS_DEPLOYMENT_TARGET
  unset CFLAGS_x86_64_apple_ios
  unset RUSTFLAGS

  #### Building for aarch64-apple-ios-sim (Simulator on Apple Silicon Macs) ####
  echo "Building for aarch64-apple-ios-sim..."

  # Set environment variables
  export CC_aarch64_apple_ios_sim="$(xcrun --sdk iphonesimulator --find clang)"
  export AR_aarch64_apple_ios_sim="$(xcrun --sdk iphonesimulator --find ar)"
  export CARGO_TARGET_AARCH64_APPLE_IOS_SIM_LINKER="$CC_aarch64_apple_ios_sim"
  # Ensure all C/C++ code built by cc crate uses a consistent min iOS Simulator version
  export IPHONEOS_DEPLOYMENT_TARGET="13.0"
  export CFLAGS_aarch64_apple_ios_sim="-mios-simulator-version-min=13.0"
  # Use panic=immediate-abort via RUSTFLAGS to completely eliminate panic handling code
  export RUSTFLAGS="-C linker=$CC_aarch64_apple_ios_sim -C link-arg=-mios-simulator-version-min=13.0 -Zunstable-options -Cpanic=immediate-abort -Zlocation-detail=none"

  # Build with nightly and -Z build-std to eliminate rust_eh_personality symbols
  cargo +$NIGHTLY_TOOLCHAIN build \
    --lib --profile=$PROFILE \
    -Z build-std=std,panic_abort \
    -Z build-std-features=optimize_for_size \
    -Z unstable-options \
    --no-default-features \
    --features=$FEATURES \
    --target aarch64-apple-ios-sim \
    -p yttrium

  # Unset environment variables
  unset CC_aarch64_apple_ios_sim
  unset AR_aarch64_apple_ios_sim
  unset CARGO_TARGET_AARCH64_APPLE_IOS_SIM_LINKER
  unset IPHONEOS_DEPLOYMENT_TARGET
  unset CFLAGS_aarch64_apple_ios_sim
  unset RUSTFLAGS
}

generate_ffi() {
  echo "Generating framework module mapping and FFI bindings..."
  cargo +$NIGHTLY_TOOLCHAIN run -p yttrium --no-default-features --features=$FEATURES,uniffi/cli --bin uniffi-bindgen generate \
    --library target/aarch64-apple-ios/$PROFILE/lib$PACKAGE_NAME.dylib \
    --language swift \
    --out-dir target/uniffi-xcframework-staging
}

patch_swift_for_swift6() {
  echo "Patching generated Swift for Swift 6 compatibility..."
  local swift_file="target/uniffi-xcframework-staging/yttrium.swift"

  # Rename 'bytes' parameter to 'byteArray' to avoid collision with Data.bytes (SE-0456)
  # This is backwards compatible - works on both Swift 5.x and Swift 6.x
  sed -i '' 's/init(bytes: \[UInt8\])/init(byteArray: [UInt8])/g' "$swift_file"
  sed -i '' 's/let rbuf = bytes\.withUnsafeBufferPointer/let rbuf = byteArray.withUnsafeBufferPointer/g' "$swift_file"
  sed -i '' 's/RustBuffer(bytes: writer)/RustBuffer(byteArray: writer)/g' "$swift_file"

  # Deprecate CollectDataAction.fields in favor of url/schema
  sed -i '' 's/public var fields: \[CollectDataField\]/@available(*, deprecated, message: "Use url or schema instead.")\
    public var fields: [CollectDataField]/g' "$swift_file"

  echo "Swift 6 compatibility patch applied"
}

build_xcframework() {
  echo "Generating XCFramework..."
  rm -rf target/ios
  mkdir -p target/ios

  # Clean staging headers to avoid leftovers from previous runs
  rm -rf target/uniffi-xcframework-staging/device target/uniffi-xcframework-staging/simulator

  # IMPORTANT: Headers MUST be placed in a namespaced subdirectory (yttriumFFI/) to avoid
  # conflicts with other packages like swift-sodium that also use module.modulemap.
  # DO NOT flatten headers to the root - this causes "Multiple commands produce module.modulemap"
  # errors when users have multiple XCFrameworks in their project.
  # See: https://github.com/jessegrosjean/swift-cargo-problem

  # Create headers directory structure for device (namespaced to avoid collisions)
  mkdir -p target/uniffi-xcframework-staging/device/Headers/yttriumFFI
  
  if [ -d "target/uniffi-xcframework-staging/yttriumFFI" ]; then
    cp target/uniffi-xcframework-staging/yttriumFFI/yttriumFFI.h target/uniffi-xcframework-staging/device/Headers/yttriumFFI/yttriumFFI.h || true
    cp target/uniffi-xcframework-staging/yttriumFFI/module.modulemap target/uniffi-xcframework-staging/device/Headers/yttriumFFI/module.modulemap || true
  else
    # When uniffi-bindgen generates flat files, create the structure manually
    cp target/uniffi-xcframework-staging/yttriumFFI.h target/uniffi-xcframework-staging/device/Headers/yttriumFFI/yttriumFFI.h || true
    cp target/uniffi-xcframework-staging/yttriumFFI.modulemap target/uniffi-xcframework-staging/device/Headers/yttriumFFI/module.modulemap || true
  fi

  # Create headers directory structure for simulator (namespaced to avoid collisions)
  mkdir -p target/uniffi-xcframework-staging/simulator/Headers/yttriumFFI
  
  if [ -d "target/uniffi-xcframework-staging/yttriumFFI" ]; then
    cp target/uniffi-xcframework-staging/yttriumFFI/yttriumFFI.h target/uniffi-xcframework-staging/simulator/Headers/yttriumFFI/yttriumFFI.h || true
    cp target/uniffi-xcframework-staging/yttriumFFI/module.modulemap target/uniffi-xcframework-staging/simulator/Headers/yttriumFFI/module.modulemap || true
  else
    # When uniffi-bindgen generates flat files, create the structure manually
    cp target/uniffi-xcframework-staging/yttriumFFI.h target/uniffi-xcframework-staging/simulator/Headers/yttriumFFI/yttriumFFI.h || true
    cp target/uniffi-xcframework-staging/yttriumFFI.modulemap target/uniffi-xcframework-staging/simulator/Headers/yttriumFFI/module.modulemap || true
  fi

  local libraries=(
    -library "target/aarch64-apple-ios/$PROFILE/lib$1.a"
    -headers target/uniffi-xcframework-staging/device/Headers
  )
  if [ "$DEVICE_ONLY" != "1" ]; then
    libraries+=(
      -library "$fat_simulator_lib_dir/lib$1.a"
      -headers target/uniffi-xcframework-staging/simulator/Headers
    )
  fi

  xcodebuild -create-xcframework \
      "${libraries[@]}" \
      -output "target/ios/lib$1.xcframework"
}

create_fat_simulator_lib() {
  echo "Creating a fat library for x86_64 and aarch64 simulators..."
  mkdir -p "$fat_simulator_lib_dir"
  lipo -create \
      "target/x86_64-apple-ios/$PROFILE/lib$1.a" \
      "target/aarch64-apple-ios-sim/$PROFILE/lib$1.a" \
      -output "$fat_simulator_lib_dir/lib$1.a"
}

copy_swift_sources() {
  echo "Copying Swift source files to package..."
  # Ensure the Swift package sources directory exists
  mkdir -p platforms/swift/Sources/Yttrium
  
  # Copy the generated Swift file
  cp target/uniffi-xcframework-staging/yttrium.swift platforms/swift/Sources/Yttrium/
}

# Add the nightly toolchain with rust-src component (required for -Z build-std)
rustup toolchain install $NIGHTLY_TOOLCHAIN --component rust-src
rustup target add aarch64-apple-ios --toolchain $NIGHTLY_TOOLCHAIN
if [ "$DEVICE_ONLY" != "1" ]; then
  rustup target add x86_64-apple-ios --toolchain $NIGHTLY_TOOLCHAIN
  rustup target add aarch64-apple-ios-sim --toolchain $NIGHTLY_TOOLCHAIN
fi

# Execute the build steps
build_rust_libraries
generate_ffi $PACKAGE_NAME
patch_swift_for_swift6
if [ "$DEVICE_ONLY" != "1" ]; then
  create_fat_simulator_lib $PACKAGE_NAME
fi
build_xcframework $PACKAGE_NAME
copy_swift_sources
