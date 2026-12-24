#!/usr/bin/env bash
# Construye CaudalGhost desde el código en Ubuntu o Debian. Solo hace falta tener git:
#
#   git clone https://github.com/ParloxNetwork/caudalghost && cd caudalghost && ./scripts/construir.sh
#
#   ./scripts/construir.sh              # edición de escritorio
#   ./scripts/construir.sh server       # edición de servidor, sin GUI
#   ./scripts/construir.sh server -y    # sin preguntar
#
# Pide sudo solo para los paquetes del sistema que falten. Rust, Node y bpf-linker van dentro de
# target/herramientas, en las mismas versiones con las que se hizo el paquete publicado: no tocan
# las que ya tengas y desaparecen al borrar esta carpeta. Si se corta, ejecútalo otra vez y sigue.
set -euo pipefail

# De tu entorno solo pasa lo que hace falta: con variables de otro Rust o de otro Node (RUSTC,
# CARGO_TARGET_DIR, NODE_ENV…) la compilación fallaría, escribiría fuera de aquí o saldría distinta.
for v in $(compgen -e); do
    case "$v" in
        HOME | USER | LOGNAME | TERM | LANG | LC_* | SSL_CERT_* | *_proxy | *_PROXY) ;;
        *) unset "$v" 2>/dev/null || true ;;
    esac
done
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# Cada descarga directa lleva su SHA-256. rustup, cargo y npm comprueban las suyas.
RUSTUP=1.29.0
RUSTUP_SHA=4acc9acc76d5079515b46346a485974457b5a79893cfb01112423c89aeb5aa10
RUST=1.96.0
# Compila la pieza eBPF. Tiene que ir con un bpf-linker que entienda su LLVM: se suben juntos, y
# después hay que cargarla en los kernels soportados (scripts/probar-sensor.py).
NIGHTLY=nightly-2026-06-11
BPF_LINKER=0.10.3
BPF_LINKER_SHA=0fa4645d2dfbb5cafe6231b0aa9fad4f1430bd0871e3bd7319e82d827bf6262c
NODE=22.24.0
NODE_SHA=d97f6cf3dcda8aac8401ffc168b0e6b6debb387a10816752e40e4bc88de33fa2
CARGO_DEB=3.7.0

# La orden también se ofrece en la web en inglés.
case "${LC_ALL:-${LC_MESSAGES:-${LANG:-}}}" in es*) es=1 ;; *) es= ;; esac
di() { if [ -n "$es" ]; then printf '%b\n' "$1"; else printf '%b\n' "$2"; fi; }
falla() { di "$@" >&2; exit 1; }

edicion=desktop
preguntar=1
for a in "$@"; do
    case "$a" in
        desktop | escritorio) edicion=desktop ;;
        server | servidor) edicion=server ;;
        -y | --yes) preguntar= ;;
        *) falla "uso: $0 [desktop|server] [-y]" "usage: $0 [desktop|server] [-y]" ;;
    esac
done

if [ "$(uname -m)" != x86_64 ] || ! command -v apt-get >/dev/null; then
    falla "Este guion es para Ubuntu y Debian de 64 bits (amd64)." \
        "This script is for 64-bit (amd64) Ubuntu and Debian."
fi

paquetes=(build-essential ca-certificates curl git libacl1-dev pkg-config)
if [ "$edicion" = desktop ]; then
    paquetes+=(libgtk-3-dev librsvg2-dev libwebkit2gtk-4.1-dev xz-utils)
    gigas=7
    paquete=caudalghost
    nombre="de escritorio"
    herramientas="Rust, Node y bpf-linker"
    tools="Rust, Node, and bpf-linker"
else
    gigas=4
    paquete=caudalghost-server
    nombre="de servidor"
    herramientas="Rust y bpf-linker"
    tools="Rust and bpf-linker"
fi
faltan=()
for p in "${paquetes[@]}"; do
    [ "$(dpkg-query -W -f '${db:Status-Status}' "$p" 2>/dev/null)" = installed ] || faltan+=("$p")
done

raiz=sudo
[ "$(id -u)" -ne 0 ] || raiz=
if [ ${#faltan[@]} -gt 0 ] && [ -n "$raiz" ] && ! command -v sudo >/dev/null; then
    falla "Faltan paquetes y aquí no hay sudo. Instálalos como root y vuelve a ejecutar este guion:\n\n  apt-get install ${faltan[*]}" \
        "Some packages are missing and there is no sudo here. Install them as root, then run this script again:\n\n  apt-get install ${faltan[*]}"
fi

libres=$(($(df --output=avail -k . | tail -1) / 1024 / 1024))
if [ ! -d target ] && [ "$libres" -lt "$gigas" ]; then
    falla "Hacen falta unos $gigas GB libres en este disco, y quedan $libres." \
        "This needs about $gigas GB free on this disk, and there are $libres left."
fi

di "\nCaudalGhost: construir la edición $nombre desde el código\n" "\nCaudalGhost: building the $edicion edition from source\n"
if [ ${#faltan[@]} -gt 0 ]; then
    di "  1. Instalar con sudo:  ${faltan[*]}" "  1. Install with sudo:  ${faltan[*]}"
else
    di "  1. Paquetes del sistema: ya están todos." "  1. System packages: all present."
fi
di "  2. Descargar $herramientas dentro de target/herramientas" "  2. Download $tools into target/herramientas"
di "  3. Compilar, y dejar el .deb en target/debian\n" "  3. Compile, and leave the .deb in target/debian\n"
di "Necesita unos $gigas GB de disco y puede tardar más de 10 minutos." \
    "It needs about $gigas GB of disk and may take over 10 minutes."
di "Al borrar esta carpeta desaparece todo, menos los paquetes del paso 1." \
    "Deleting this folder removes everything except the packages from step 1."
if [ -n "$preguntar" ] && [ -t 0 ]; then
    read -rp "$(di '¿Seguir? [S/n] ' 'Continue? [Y/n] ')" r
    case "$r" in [nN]*) exit 1 ;; esac
fi

if [ ${#faltan[@]} -gt 0 ]; then
    $raiz apt-get update
    $raiz apt-get install -y --no-install-recommends "${faltan[@]}"
fi

H="$PWD/target/herramientas"
mkdir -p "$H/bin"
export RUSTUP_HOME="$H/rustup" CARGO_HOME="$H/cargo" npm_config_cache="$H/npm" NODE_COMPILE_CACHE="$H/node-cache"
export PATH="$H/bin:$CARGO_HOME/bin:$H/node/bin:$PATH"
export CAUDALGHOST_NIGHTLY="$NIGHTLY"
# cargo lee ~/.cargo/config.toml si esta carpeta está dentro de tu home. Esto manda sobre él.
export CARGO_TARGET_DIR=target RUSTFLAGS= RUSTC_WRAPPER= RUSTC_WORKSPACE_WRAPPER=
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=cc

baja() { # url sha256 archivo
    echo "==> $1"
    curl --proto '=https' --tlsv1.2 -fL --retry 3 --progress-bar -o "$3" "$1"
    echo "$2  $3" | sha256sum -c --quiet || falla "La descarga no coincide con su SHA-256: $1" "Download doesn't match its SHA-256: $1"
}

if [ ! -x "$CARGO_HOME/bin/cargo" ]; then
    baja "https://static.rust-lang.org/rustup/archive/$RUSTUP/x86_64-unknown-linux-gnu/rustup-init" "$RUSTUP_SHA" "$H/rustup-init"
    chmod +x "$H/rustup-init"
    # Sin esto, rustup-init se niega si ya hay otro Rust en el sistema.
    RUSTUP_INIT_SKIP_PATH_CHECK=yes "$H/rustup-init" -y --no-modify-path --profile minimal --default-toolchain none
    rm "$H/rustup-init"
fi
rustup set auto-self-update disable

# rustup no sabe seguir una instalación cortada («detected conflict»): la que no llegó al final se
# borra y empieza de nuevo.
instala_rust() { # versión, opciones…
    [ ! -e "$H/$1.listo" ] || return 0
    rm -rf "$RUSTUP_HOME/toolchains/$1"-*
    rustup toolchain install "$@" --profile minimal
    touch "$H/$1.listo"
}
instala_rust "$RUST"
rustup default "$RUST"
instala_rust "$NIGHTLY" --component rust-src

if [ ! -x "$H/bin/bpf-linker" ]; then
    baja "https://github.com/aya-rs/bpf-linker/releases/download/v$BPF_LINKER/bpf-linker-x86_64-unknown-linux-musl.tar.gz" "$BPF_LINKER_SHA" "$H/bpf-linker.tar.gz"
    tar -xzf "$H/bpf-linker.tar.gz" -C "$H" bpf-linker
    mv "$H/bpf-linker" "$H/bin/"
    rm "$H/bpf-linker.tar.gz"
fi

cargo install --locked --quiet --root "$CARGO_HOME" --target-dir "$H/cargo-deb" --version "$CARGO_DEB" cargo-deb
rm -rf "$H/cargo-deb"

if [ "$edicion" = desktop ]; then
    if [ ! -x "$H/node/bin/npm" ]; then
        baja "https://nodejs.org/dist/v$NODE/node-v$NODE-linux-x64.tar.xz" "$NODE_SHA" "$H/node.tar.xz"
        rm -rf "$H/node" "$H/node.a-medias" && mkdir "$H/node.a-medias"
        tar -xJf "$H/node.tar.xz" -C "$H/node.a-medias" --strip-components=1
        mv "$H/node.a-medias" "$H/node"
        rm "$H/node.tar.xz"
    fi
    (cd crates/caudalghost-gui && npm ci --include=dev --no-audit --no-fund)
fi

./scripts/build-debs.sh "$edicion"

# Puede haber otros: la otra edición, o una versión anterior.
deb=$(ls -t "target/debian/$paquete"_*.deb | head -1)
di "\nListo. Para instalarlo:\n\n  sudo apt install ./$deb\n" "\nDone. To install it:\n\n  sudo apt install ./$deb\n"
