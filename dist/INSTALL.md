# Instalar CaudalGhost (Debian/Ubuntu)

Hay dos ediciones, un solo paquete `.deb` cada una. Escoge una: no conviven en la misma
máquina.

| Edición | Paquete | Trae |
|---|---|---|
| Escritorio | `caudalghost` | daemon + CLI + GUI |
| Servidor | `caudalghost-server` | daemon + CLI, sin dependencias gráficas |

Requiere Ubuntu 24.04+ o Debian 13+ (64 bits), con systemd.

Los dos están ya construidos en [Releases](https://github.com/ParloxNetwork/caudalghost/releases/latest). Con uno
de ellos descargado, salta al paso 2.

## 1. Construir los paquetes

Con git instalado, una línea hace el resto, también en un sistema limpio:

```bash
git clone https://github.com/ParloxNetwork/caudalghost && cd caudalghost && ./scripts/construir.sh
```

Instala con sudo los paquetes del sistema que falten, descarga las herramientas dentro de
`target/herramientas` (en las versiones del paquete publicado, sin tocar las tuyas) y compila. Para la
edición de servidor, añade `server`. Antes de empezar explica lo que hará y pregunta. Si se corta,
ejecuta `./scripts/construir.sh` otra vez dentro de la carpeta: sigue donde iba.

### A mano

Dependencias del sistema:

```bash
sudo apt install build-essential pkg-config libacl1-dev \
                 libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev   # estas tres, solo para la GUI
```

Herramientas de Rust (con [rustup](https://rustup.rs)) y, para la GUI, Node 22 con npm:

```bash
rustup toolchain install stable
rustup toolchain install nightly --component rust-src   # compila la pieza eBPF
cargo install --locked cargo-deb
```

La pieza eBPF necesita además `bpf-linker`: usa el
[binario oficial](https://github.com/aya-rs/bpf-linker/releases) y déjalo en tu `PATH`.

```bash
( cd crates/caudalghost-gui && npm ci )
./scripts/build-debs.sh            # las dos ediciones
./scripts/build-debs.sh server     # solo la de servidor (no necesita Node ni las libs de la GUI)
```

Los `.deb` quedan en `target/debian/`.

## 2. Instalar

Desde la carpeta donde esté el `.deb` (`target/debian/`, si lo has construido):

```bash
sudo apt install ./caudalghost_*_amd64.deb           # escritorio
sudo apt install ./caudalghost-server_*_amd64.deb    # servidor
```

Es el único paso con privilegios. El paquete crea el usuario de sistema `caudalghost`,
instala y arranca el servicio, y añade la regla de polkit que permite ver nombres de host
en vez de IPs. Una versión nueva se instala igual, encima, y conserva el histórico.

Los nombres de host salen de systemd-resolved. Hacen falta Ubuntu 26.04 o Debian 13, y tener
`systemd-resolved` y `polkitd` instalados. En Ubuntu 24.04 el sistema no permite leerlos sin ser
root, así que se ven las IP; el resto funciona igual.

## 3. Quién puede consultar

- **Escritorio:** cualquier usuario con la sesión iniciada, sin volver a entrar ni usar sudo.
- **Servidor:** solo los miembros del grupo `caudalghost`. Quien instala queda dentro; para
  sumar a alguien, `sudo usermod -aG caudalghost <usuario>`. El cambio se aplica al volver a
  iniciar sesión.

## 4. Comprobar

```bash
systemctl status caudalghostd        # activo, como usuario caudalghost
caudalghost ping                     # responde, sin sudo; debe decir «eBPF: activo»
caudalghost hosts 5m                 # nombres de host (o IP, según el punto 2)
```

## Desinstalar

```bash
sudo apt remove caudalghost          # conserva el histórico
sudo apt purge caudalghost           # lo borra también (/var/lib/caudalghost)
```

En la edición servidor, el paquete es `caudalghost-server`.
