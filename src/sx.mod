entry "./src/main.sx"
version "v0.0.1"
spectre_version "v0.0.18"

build release {
    action "mkdir -p $OUT && cc -O3 -c ./src/crypto/blake3_c.c -o $OUT/blake3_c.o && spectre ./src/main.sx -release -link-obj:$OUT/blake3_c.o -o ./vn"
    flags "-release"
    output "./vn"
    windows {
        output "vn.exe"
    }
}

build dev {
    action "mkdir -p $OUT && cc -O3 -c ./src/crypto/blake3_c.c -o $OUT/blake3_c.o && spectre ./src/main.sx -link-obj:$OUT/blake3_c.o -o ./vn-dev"
    output "./vn-dev"
    windows {
        output "vn-dev.exe"
    }
}
