# R8 rules applied to apps that consume yttrium-wcpay.
# JNA binds native functions, Structure fields (by @FieldOrder name) and
# Callback methods by reflection, so JNA and every class that extends it
# (the bindings' Library interface, RustBuffer and the other Structures,
# the Callbacks) must keep their names and members. The rest of the uniffi
# bindings can be shrunk to what the app calls.
-dontwarn java.awt.**
-keepattributes RuntimeVisibleAnnotations
-keep class com.sun.jna.** { *; }
-keep class * extends com.sun.jna.** { *; }
