entry "./src/main.sx"
version "v0.0.1"
spectre_version "v0.0.18"

var {
    NATIVE_ARCH=auto
    darwin.aarch64 { NATIVE_ARCH=aarch64 }
    darwin.x86_64  { NATIVE_ARCH=x86_64 }
    linux.aarch64  { NATIVE_ARCH=aarch64 }
    linux.x86_64   { NATIVE_ARCH=x86_64 }
}

build release {
    action "./build-native.sh $OUT $NATIVE_ARCH && spectre ./src/main.sx"
    flags "-release -link-obj:$OUT/veins_native.o"
    output "./vn"
    windows {
        output "vn.exe"
    }
}

build dev {
    action "./build-native.sh $OUT $NATIVE_ARCH && spectre ./src/main.sx"
    flags "-link-obj:$OUT/veins_native.o"
    output "./vn-dev"
    windows {
        output "vn-dev.exe"
    }
}
