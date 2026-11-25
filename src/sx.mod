entry "./src/main.sx"
version "v0.0.1"
spectre_version "v0.0.18"

build release {
    flags "-release"
    output "./vein"
}

build dev {
    output "./vein-dev"
}
