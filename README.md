<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="brand/logo/caudalghost-lockup.svg">
  <img alt="CaudalGhost" src="brand/logo/caudalghost-lockup-light.svg" width="380">
</picture>

### El instrumento sereno que mide el caudal de tu red — observa, jamás interfiere.

[![Licencia](https://img.shields.io/badge/licencia-AGPL--3.0-22D3EE)](LICENSE)
[![Versión](https://img.shields.io/github/v/tag/ParloxNetwork/caudalghost?sort=semver&label=versi%C3%B3n&color=0E7490)](CHANGELOG.md)
[![Plataforma](https://img.shields.io/badge/Linux-Debian_·_Ubuntu-5A7079)](#-instalación)
[![Hecho por Parlox Network](https://img.shields.io/badge/hecho_por-Parlox_Network-E3262E)](https://caudalghost.parlox.net)

**Español** · [English](#-english)

</div>

---

**CaudalGhost** te muestra **qué aplicaciones consumen tu conexión y con qué hosts hablan** —
medido por interfaz y por aplicación con **eBPF**, con histórico escalonado en **SQLite** y un
panel **en vivo**. Es **telemetría pura**: solo observa, no es un firewall y **nada llama a casa**.

### Tres caras

Un mismo `daemon`, tres formas de mirarlo:

| | | |
|---|---|---|
| **CLI** — `caudalghost` | consultas de un disparo, **scriptables** (`table`/`json`/`csv`/`ndjson`) | para cron, systemd y pipelines con `jq` |
| **TUI** — `caudalghost live` | dashboard interactivo a **pantalla completa** en la terminal | apps · interfaces · hosts, en vivo o histórico |
| **GUI** — `caudalghost-gui` | app de **escritorio** con gráficos fluidos | para el día a día |

```console
$ caudalghost serie hoy
📈 serie · rango: hoy · cubo: hora
▃▁▁▂▅▇█▆▄▃▂▁▂▃▅▃▁▁
┌─────────────┬───────────┬───────────┬───────────┐
│ tiempo      ┆        rx ┆        tx ┆     total │
╞═════════════╪═══════════╪═══════════╪═══════════╡
│ 09:00       ┆  40.9 MiB ┆ 144.3 MiB ┆ 185.1 MiB │
│ 10:00       ┆  12.4 MiB ┆   3.1 MiB ┆  15.5 MiB │
│ 11:00       ┆   4.6 MiB ┆   2.7 MiB ┆   7.3 MiB │
│ Σ total     ┆   1.1 GiB ┆ 402.7 MiB ┆   1.5 GiB │
└─────────────┴───────────┴───────────┴───────────┘

$ caudalghost top hoy -n 3 -o csv --fields app,total
app,total
firefox,820.4 MiB
thunderbird,73.2 MiB
syncthing,41.9 MiB
```

<sub>*(datos de ejemplo)*</sub>

### 📦 Instalación

Dos ediciones `.deb`, para Ubuntu 24.04+ y Debian 13+. Cada una se descarga y se instala con una sola línea.

**Escritorio** (`caudalghost`) — daemon + CLI + GUI:

```bash
wget -O /tmp/caudalghost.deb https://github.com/ParloxNetwork/caudalghost/releases/download/v0.9.0/caudalghost_0.9.0-1_amd64.deb && sudo apt install /tmp/caudalghost.deb
```

**Servidor** (`caudalghost-server`) — daemon + CLI, sin dependencias gráficas:

```bash
wget -O /tmp/caudalghost.deb https://github.com/ParloxNetwork/caudalghost/releases/download/v0.9.0/caudalghost-server_0.9.0-1_amd64.deb && sudo apt install /tmp/caudalghost.deb
```

Si prefieres los archivos, están en [Releases](https://github.com/ParloxNetwork/caudalghost/releases/latest). Y si
prefieres compilarlos tú, otra línea lo hace todo:

```bash
git clone https://github.com/ParloxNetwork/caudalghost && cd caudalghost && ./scripts/construir.sh
```

Más detalle en la [guía de instalación](dist/INSTALL.md).

### 📏 Qué mide el total

El total es lo que cruza tus **interfaces físicas** (Ethernet, Wi-Fi, módem). La VPN, los puentes
y Docker se listan aparte: sus bytes ya pasan por la física, y sumarlos los contaría dos veces. El
mismo rango da la misma cifra en la CLI, la TUI y la GUI.

### 🎯 Qué mide cada app

Los bytes que el programa **envió y recibió de verdad** por TCP y UDP, contados una vez, cuando el
kernel confirma que los movió. Lo que no sale del equipo (loopback, contenedores y máquinas
virtuales locales) no cuenta.

La suma de las apps no tiene por qué dar el total: la tarjeta cuenta además las cabeceras, las
retransmisiones y lo que no es TCP ni UDP. Y con una VPN que corre como programa (OpenVPN,
Tailscale), el mismo tráfico aparece en la app y en la VPN.

### 🛡️ Privacidad y seguridad

- **Solo observa** — mide bytes, no inspecciona contenido ni bloquea nada (no es un firewall).
- **Nada llama a casa** — sin telemetría externa; tus datos viven en tu máquina (SQLite local).
- **Sin `sudo` para el servicio** — el `daemon` corre con capacidades acotadas (`CAP_BPF`/`CAP_PERFMON`), no como root.
- **Software libre** — [AGPL-3.0-only](LICENSE).

### 📖 Más

Documentación, capturas de la GUI y el porqué del diseño en **[caudalghost.parlox.net](https://caudalghost.parlox.net)**.

---

<a id="-english"></a>

## 🇬🇧 English

**CaudalGhost** shows you **which apps use your connection and which hosts they talk to** —
measured per interface and per application with **eBPF**, with tiered history in **SQLite** and a
**live** dashboard. It's **pure telemetry**: it only watches — it is not a firewall and **nothing
phones home**.

### Three faces

One `daemon`, three ways to look at it:

| | | |
|---|---|---|
| **CLI** — `caudalghost` | one-shot, **scriptable** queries (`table`/`json`/`csv`/`ndjson`) | for cron, systemd and `jq` pipelines |
| **TUI** — `caudalghost live` | interactive **full-screen** terminal dashboard | apps · interfaces · hosts, live or historical |
| **GUI** — `caudalghost-gui` | **desktop** app with fluid charts | for everyday use |

```console
$ caudalghost serie hoy      # "hoy" = today
📈 serie · rango: hoy · cubo: hora
▃▁▁▂▅▇█▆▄▃▂▁▂▃▅▃▁▁
┌─────────────┬───────────┬───────────┬───────────┐
│ tiempo      ┆        rx ┆        tx ┆     total │
│ 09:00       ┆  40.9 MiB ┆ 144.3 MiB ┆ 185.1 MiB │
│ Σ total     ┆   1.1 GiB ┆ 402.7 MiB ┆   1.5 GiB │
└─────────────┴───────────┴───────────┴───────────┘
```

<sub>*(sample data; the interface is in Spanish)*</sub>

### 📦 Install

Two `.deb` editions, for Ubuntu 24.04+ and Debian 13+. Each one downloads and installs with a single line.

**Desktop** (`caudalghost`) — daemon + CLI + GUI:

```bash
wget -O /tmp/caudalghost.deb https://github.com/ParloxNetwork/caudalghost/releases/download/v0.9.0/caudalghost_0.9.0-1_amd64.deb && sudo apt install /tmp/caudalghost.deb
```

**Server** (`caudalghost-server`) — daemon + CLI, no graphical dependencies:

```bash
wget -O /tmp/caudalghost.deb https://github.com/ParloxNetwork/caudalghost/releases/download/v0.9.0/caudalghost-server_0.9.0-1_amd64.deb && sudo apt install /tmp/caudalghost.deb
```

If you'd rather have the files, they're in [Releases](https://github.com/ParloxNetwork/caudalghost/releases/latest).
And if you'd rather build them yourself, another line does it all:

```bash
git clone https://github.com/ParloxNetwork/caudalghost && cd caudalghost && ./scripts/construir.sh
```

More detail in the [install guide (Spanish)](dist/INSTALL.md).

### 📏 What the total counts

The total is what crosses your **physical interfaces** (Ethernet, Wi-Fi, modem). VPNs, bridges and
Docker are listed separately: their bytes already go through a physical one, so adding them would
count them twice. The same range gives the same figure in the CLI, the TUI and the GUI.

### 🎯 What each app counts

The bytes the program **really sent and received** over TCP and UDP, counted once, when the kernel
confirms it moved them. Whatever stays inside the machine (loopback, local containers and virtual
machines) does not count.

The apps do not have to add up to the total: the network card also counts headers, retransmissions
and anything that is not TCP or UDP. And with a VPN that runs as a program (OpenVPN, Tailscale),
the same traffic shows up under both the app and the VPN.

### 🛡️ Privacy & security

- **Watches only** — counts bytes, never inspects content or blocks anything (not a firewall).
- **Nothing phones home** — no external telemetry; your data stays on your machine (local SQLite).
- **No `sudo` for the service** — the `daemon` runs with scoped capabilities (`CAP_BPF`/`CAP_PERFMON`), not as root.
- **Free software** — [AGPL-3.0-only](LICENSE).

### 📖 More

Docs, GUI screenshots and the design rationale live at **[caudalghost.parlox.net](https://caudalghost.parlox.net)**.

---

<div align="center">
<sub>Hecho con ❤ por <a href="https://caudalghost.parlox.net"><b>Parlox Network</b></a> · AGPL-3.0-only</sub>
</div>
