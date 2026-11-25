entry "./src/main.sx"
version "v0.0.1"
spectre_version "v0.0.18"

build release {
    flags "-release"
    output "./vn"
    windows {
        output "vn.exe"
    }
}

build dev {
    output "./vn-dev"
    windows {
        output "vn-dev.exe"
    }
}
