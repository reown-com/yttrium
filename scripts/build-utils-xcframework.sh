#!/usr/bin/env zsh

set -e
set -u

PACKAGE_NAME="yttrium"
# Use chain_abstraction_client which will include Sui code without explicit sui feature
FEATURES="ios,eip155,chain_abstraction_client,solana,stacks,sui,ton,tron,clear_signing,evm_signing"
# CI overrides: XCFRAMEWORK_PROFILE selects a cargo profile, and
# XCFRAMEWORK_DEVICE_ONLY=1 skips the simulator slices.
PROFILE="${XCFRAMEWORK_PROFILE:-xcframework-release}"
DEVICE_ONLY="${XCFRAMEWORK_DEVICE_ONLY:-0}"
# Pinned nightly: allocative 0.3.4 (via sui-sdk -> starlark) fails to compile
# on newer nightlies where `!` and `Infallible` impls conflict (E0119).
# Remove the pin once starlark/allocative ship a fix.
NIGHTLY_TOOLCHAIN="nightly-2026-02-03"
fat_simulator_lib_dir="target/ios-simulator-fat/$PROFILE-utils"
swift_package_dir="platforms/swift/Sources/YttriumUtils"
ORIG_FFI_MODULE_NAME="yttriumFFI"
UTILS_FFI_MODULE_NAME="yttriumUtilsFFI"

build_rust_libraries() {
  #### Building for aarch64-apple-ios (Physical Devices) ####
  echo "Building for aarch64-apple-ios..."

  # Set environment variables
  export CC_aarch64_apple_ios="$(xcrun --sdk iphoneos --find clang)"
  export AR_aarch64_apple_ios="$(xcrun --sdk iphoneos --find ar)"
  export CARGO_TARGET_AARCH64_APPLE_IOS_LINKER="$CC_aarch64_apple_ios"
  # Ensure C/C++ built via cc crate uses consistent min iOS version
  export IPHONEOS_DEPLOYMENT_TARGET="13.0"
  export CFLAGS_aarch64_apple_ios="-miphoneos-version-min=13.0"
  # Use panic=immediate-abort via RUSTFLAGS to completely eliminate panic handling code
  export RUSTFLAGS="-C linker=$CC_aarch64_apple_ios -C link-arg=-miphoneos-version-min=13.0 -Zunstable-options -Cpanic=immediate-abort"

  # Build with nightly and -Z build-std to eliminate rust_eh_personality symbols
  cargo +$NIGHTLY_TOOLCHAIN build \
    --lib --profile=$PROFILE \
    -Z build-std=std,panic_abort \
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
  # Ensure C/C++ built via cc crate uses consistent min iOS Simulator version
  export IPHONEOS_DEPLOYMENT_TARGET="13.0"
  export CFLAGS_x86_64_apple_ios="-mios-simulator-version-min=13.0"
  # Use panic=immediate-abort via RUSTFLAGS to completely eliminate panic handling code
  export RUSTFLAGS="-C linker=$CC_x86_64_apple_ios -C link-arg=-mios-simulator-version-min=13.0 -Zunstable-options -Cpanic=immediate-abort"

  cargo +$NIGHTLY_TOOLCHAIN build \
    --lib --profile=$PROFILE \
    -Z build-std=std,panic_abort \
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
  # Ensure C/C++ built via cc crate uses consistent min iOS Simulator version
  export IPHONEOS_DEPLOYMENT_TARGET="13.0"
  export CFLAGS_aarch64_apple_ios_sim="-mios-simulator-version-min=13.0"
  # Use panic=immediate-abort via RUSTFLAGS to completely eliminate panic handling code
  export RUSTFLAGS="-C linker=$CC_aarch64_apple_ios_sim -C link-arg=-mios-simulator-version-min=13.0 -Zunstable-options -Cpanic=immediate-abort"

  cargo +$NIGHTLY_TOOLCHAIN build \
    --lib --profile=$PROFILE \
    -Z build-std=std,panic_abort \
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
  echo "Generating framework module mapping and FFI bindings for Utils..."
  cargo +$NIGHTLY_TOOLCHAIN run -p yttrium --no-default-features --features=$FEATURES,uniffi/cli --bin uniffi-bindgen generate \
    --library target/aarch64-apple-ios/$PROFILE/lib$PACKAGE_NAME.dylib \
    --language swift \
    --out-dir target/uniffi-xcframework-staging-utils
}

patch_swift_for_swift6() {
  echo "Patching generated Swift for Swift 6 compatibility..."
  local swift_file="target/uniffi-xcframework-staging-utils/yttrium.swift"

  # Rename 'bytes' parameter to 'byteArray' to avoid collision with Data.bytes (SE-0456)
  # This is backwards compatible - works on both Swift 5.x and Swift 6.x
  sed -i '' 's/init(bytes: \[UInt8\])/init(byteArray: [UInt8])/g' "$swift_file"
  sed -i '' 's/let rbuf = bytes\.withUnsafeBufferPointer/let rbuf = byteArray.withUnsafeBufferPointer/g' "$swift_file"
  sed -i '' 's/RustBuffer(bytes: writer)/RustBuffer(byteArray: writer)/g' "$swift_file"

  echo "Swift 6 compatibility patch applied"
}

rename_ffi_module() {
  echo "Namespacing FFI module to ${UTILS_FFI_MODULE_NAME}..."
  local staging="target/uniffi-xcframework-staging-utils"

  # Directory case
  if [ -d "$staging/$ORIG_FFI_MODULE_NAME" ]; then
    rm -rf "$staging/$UTILS_FFI_MODULE_NAME"
    mkdir -p "$staging/$UTILS_FFI_MODULE_NAME"
    cp -R "$staging/$ORIG_FFI_MODULE_NAME/." "$staging/$UTILS_FFI_MODULE_NAME/"
    # Rename header to avoid collision and update modulemap
    if [ -f "$staging/$UTILS_FFI_MODULE_NAME/yttriumFFI.h" ]; then
      mv "$staging/$UTILS_FFI_MODULE_NAME/yttriumFFI.h" "$staging/$UTILS_FFI_MODULE_NAME/${UTILS_FFI_MODULE_NAME}.h"
    fi
    # Overwrite module.modulemap to ensure correct module name and header reference
    cat > "$staging/$UTILS_FFI_MODULE_NAME/module.modulemap" <<EOF
module $UTILS_FFI_MODULE_NAME {
  header "${UTILS_FFI_MODULE_NAME}.h"
  export *
}
EOF
  else
    # Flat files case
    mkdir -p "$staging/$UTILS_FFI_MODULE_NAME"
    if [ -f "$staging/${ORIG_FFI_MODULE_NAME}.h" ]; then
      cp "$staging/${ORIG_FFI_MODULE_NAME}.h" "$staging/$UTILS_FFI_MODULE_NAME/${UTILS_FFI_MODULE_NAME}.h"
    fi
    # Create a fresh module.modulemap
    cat > "$staging/$UTILS_FFI_MODULE_NAME/module.modulemap" <<EOF
module $UTILS_FFI_MODULE_NAME {
  header "${UTILS_FFI_MODULE_NAME}.h"
  export *
}
EOF
  fi
}

build_xcframework() {
  echo "Generating YttriumUtils XCFramework..."
  rm -rf target/ios-utils
  mkdir -p target/ios-utils

  # Clean staging headers to avoid leftovers from previous runs
  rm -rf target/uniffi-xcframework-staging-utils/device target/uniffi-xcframework-staging-utils/simulator

  # Create headers directory structure for device (namespaced to avoid collisions)
  mkdir -p target/uniffi-xcframework-staging-utils/device/Headers/$UTILS_FFI_MODULE_NAME
  
  # Copy namespaced headers into namespaced folder
  if [ -d "target/uniffi-xcframework-staging-utils/$UTILS_FFI_MODULE_NAME" ]; then
    cp -R target/uniffi-xcframework-staging-utils/$UTILS_FFI_MODULE_NAME/. target/uniffi-xcframework-staging-utils/device/Headers/$UTILS_FFI_MODULE_NAME/
  else
    mkdir -p target/uniffi-xcframework-staging-utils/device/Headers/$UTILS_FFI_MODULE_NAME
    cp target/uniffi-xcframework-staging-utils/${ORIG_FFI_MODULE_NAME}.modulemap target/uniffi-xcframework-staging-utils/device/Headers/$UTILS_FFI_MODULE_NAME/module.modulemap || true
    cp target/uniffi-xcframework-staging-utils/${ORIG_FFI_MODULE_NAME}.h target/uniffi-xcframework-staging-utils/device/Headers/$UTILS_FFI_MODULE_NAME/${UTILS_FFI_MODULE_NAME}.h || true
  fi

  # Create headers directory structure for simulator (namespaced to avoid collisions)
  mkdir -p target/uniffi-xcframework-staging-utils/simulator/Headers/$UTILS_FFI_MODULE_NAME
  
  # Copy namespaced headers for simulator
  if [ -d "target/uniffi-xcframework-staging-utils/$UTILS_FFI_MODULE_NAME" ]; then
    cp -R target/uniffi-xcframework-staging-utils/$UTILS_FFI_MODULE_NAME/. target/uniffi-xcframework-staging-utils/simulator/Headers/$UTILS_FFI_MODULE_NAME/
  else
    mkdir -p target/uniffi-xcframework-staging-utils/simulator/Headers/$UTILS_FFI_MODULE_NAME
    cp target/uniffi-xcframework-staging-utils/${ORIG_FFI_MODULE_NAME}.modulemap target/uniffi-xcframework-staging-utils/simulator/Headers/$UTILS_FFI_MODULE_NAME/module.modulemap || true
    cp target/uniffi-xcframework-staging-utils/${ORIG_FFI_MODULE_NAME}.h target/uniffi-xcframework-staging-utils/simulator/Headers/$UTILS_FFI_MODULE_NAME/${UTILS_FFI_MODULE_NAME}.h || true
  fi

  # Use renamed static library filenames to avoid collisions with Core
  local device_lib_original="target/aarch64-apple-ios/$PROFILE/lib$1.a"
  local device_lib_renamed="target/aarch64-apple-ios/$PROFILE/lib$1-utils.a"
  local sim_lib_original="$fat_simulator_lib_dir/lib$1.a"
  local sim_lib_renamed="$fat_simulator_lib_dir/lib$1-utils.a"
  cp "$device_lib_original" "$device_lib_renamed"

  local libraries=(
    -library "$device_lib_renamed"
    -headers target/uniffi-xcframework-staging-utils/device/Headers
  )
  if [ "$DEVICE_ONLY" != "1" ]; then
    cp "$sim_lib_original" "$sim_lib_renamed"
    libraries+=(
      -library "$sim_lib_renamed"
      -headers target/uniffi-xcframework-staging-utils/simulator/Headers
    )
  fi

  xcodebuild -create-xcframework \
      "${libraries[@]}" \
      -output "target/ios-utils/lib$1-utils.xcframework"
}

create_fat_simulator_lib() {
  echo "Creating a fat library for x86_64 and aarch64 simulators (Utils)..."
  mkdir -p "$fat_simulator_lib_dir"
  lipo -create \
      "target/x86_64-apple-ios/$PROFILE/lib$1.a" \
      "target/aarch64-apple-ios-sim/$PROFILE/lib$1.a" \
      -output "$fat_simulator_lib_dir/lib$1.a"
}

copy_swift_sources() {
  echo "Copying Swift source files to YttriumUtils package..."
  # Ensure the Swift package sources directory exists
  mkdir -p platforms/swift/Sources/YttriumUtils
  
  # Copy the generated Swift file
  cp target/uniffi-xcframework-staging-utils/yttrium.swift platforms/swift/Sources/YttriumUtils/

  # Namespace the import to avoid clashing with Core
  sed -i '' "s/canImport($ORIG_FFI_MODULE_NAME)/canImport($UTILS_FFI_MODULE_NAME)/" platforms/swift/Sources/YttriumUtils/yttrium.swift
  sed -i '' "s/import $ORIG_FFI_MODULE_NAME/import $UTILS_FFI_MODULE_NAME/" platforms/swift/Sources/YttriumUtils/yttrium.swift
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
rename_ffi_module
if [ "$DEVICE_ONLY" != "1" ]; then
  create_fat_simulator_lib $PACKAGE_NAME
fi
build_xcframework $PACKAGE_NAME
copy_swift_sources 
