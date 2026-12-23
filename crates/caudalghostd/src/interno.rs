//! Qué remotos están dentro de este mismo equipo. Su tráfico no cruza ninguna tarjeta, así
//! que no es uso de red: no cuenta en las apps ni en los hosts.
//!
//! Es interno lo que va a:
//!
//! 1. loopback (`127.0.0.0/8`, `::1`);
//! 2. una dirección de esta máquina, en cualquier interfaz;
//! 3. la red de un puente que solo une contenedores o máquinas virtuales (Docker, libvirt).
//!    Si el puente tiene dentro una tarjeta o un túnel, es una red de verdad.
//!
//! Los túneles (WireGuard, Tailscale, OpenVPN) cuentan: ese tráfico sí sale.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::time::{Duration, Instant};

/// Cada cuánto se vuelve a mirar aunque las interfaces sean las mismas: una dirección
/// también puede cambiar.
const CADA: Duration = Duration::from_secs(10);
/// Cuánto sigue siendo interno lo que ya no está. Los últimos bytes de un contenedor se leen
/// unos segundos después de que su red desaparezca.
const GRACIA: Duration = Duration::from_secs(15);

/// Dirección de una interfaz de este equipo.
#[derive(Debug, Clone, PartialEq)]
struct Direccion {
    iface: String,
    ip: IpAddr,
    prefijo: u8,
}

/// Direcciones y redes que están dentro de este equipo.
#[derive(Default)]
pub struct Interno {
    /// (dirección, prefijo) → última vez que se vio.
    redes: HashMap<(IpAddr, u8), Instant>,
    ifaces: Vec<String>,
    mirado: Option<Instant>,
    fallando: bool,
}

impl Interno {
    /// ¿Hablar con `ip` es hablar con este mismo equipo?
    pub fn contiene(&self, ip: IpAddr) -> bool {
        ip.is_loopback() || self.redes.keys().any(|(red, p)| en_red(ip, *red, *p))
    }

    /// Relee direcciones y puentes si cambió alguna interfaz o ya pasó un rato. `ifaces` son
    /// las que hay ahora.
    pub fn refrescar(&mut self, sysfs: &Path, ifaces: &[&str], ahora: Instant) {
        if !self.toca(ifaces, ahora) {
            return;
        }
        match direcciones() {
            Ok(dirs) => {
                self.anotar(&dirs, |i| puente_interno(sysfs, i, tipo_de), ahora);
                self.fallando = false;
            }
            Err(e) if !self.fallando => {
                eprintln!(
                    "caudalghostd: no pude leer las direcciones de este equipo ({e}); \
                     sigo con las últimas conocidas"
                );
                self.fallando = true;
            }
            Err(_) => {}
        }
    }

    fn toca(&mut self, ifaces: &[&str], ahora: Instant) -> bool {
        let reciente = self.mirado.is_some_and(|t| ahora < t + CADA);
        if reciente && self.ifaces == ifaces {
            return false;
        }
        self.ifaces = ifaces.iter().map(|i| i.to_string()).collect();
        self.mirado = Some(ahora);
        true
    }

    fn anotar(
        &mut self,
        dirs: &[Direccion],
        puente_interno: impl Fn(&str) -> bool,
        ahora: Instant,
    ) {
        for d in dirs {
            let (entera, de_enlace) = match d.ip {
                IpAddr::V4(ip) => (Ipv4Addr::BITS, ip.is_link_local()),
                IpAddr::V6(ip) => (Ipv6Addr::BITS, ip.is_unicast_link_local()),
            };
            self.redes.insert((d.ip, entera as u8), ahora);
            // Las direcciones de enlace (`fe80::/64`) son las mismas en todas las interfaces:
            // no dicen si el vecino está en el puente o en la LAN.
            let red = (d.ip, d.prefijo);
            if !de_enlace && puente_interno(&d.iface) {
                self.redes.insert(red, ahora);
            } else if u32::from(d.prefijo) != entera {
                // Le han metido una tarjeta: es red desde ya, sin período de gracia.
                self.redes.remove(&red);
            }
        }
        self.redes.retain(|_, visto| ahora < *visto + GRACIA);
    }
}

/// ¿`ip` está en la red de `red/prefijo`?
fn en_red(ip: IpAddr, red: IpAddr, prefijo: u8) -> bool {
    let (distintos, ancho) = match (ip, red) {
        (IpAddr::V4(a), IpAddr::V4(b)) => (u128::from(a.to_bits() ^ b.to_bits()), Ipv4Addr::BITS),
        (IpAddr::V6(a), IpAddr::V6(b)) => (a.to_bits() ^ b.to_bits(), Ipv6Addr::BITS),
        _ => return false,
    };
    let libres = ancho.saturating_sub(prefijo.into());
    // Con prefijo 0 en IPv6 habría que desplazar los 128 bits: cualquier dirección vale.
    distintos.checked_shr(libres).unwrap_or(0) == 0
}

/// ¿`iface` es un puente cuyos puertos llevan, todos, a este mismo equipo? Con una tarjeta o
/// un túnel dentro es una red de verdad; y lo que no se reconoce, también.
fn puente_interno(sysfs: &Path, iface: &str, tipo: impl Fn(&str) -> Option<String>) -> bool {
    let dir = sysfs.join(iface);
    if !dir.join("bridge").is_dir() {
        return false;
    }
    let Ok(puertos) = std::fs::read_dir(dir.join("brif")) else {
        return false;
    };
    puertos.flatten().all(|p| {
        let tipo = p.file_name().to_str().and_then(&tipo);
        // veth: un contenedor. tun: una máquina virtual. dummy: no lleva a ningún sitio.
        matches!(tipo.as_deref(), Some("veth" | "tun" | "dummy"))
    })
}

/// Direcciones de todas las interfaces.
fn direcciones() -> std::io::Result<Vec<Direccion>> {
    let dirs = if_addrs::get_if_addrs()?.into_iter().map(|i| {
        let prefijo = match &i.addr {
            if_addrs::IfAddr::V4(a) => a.prefixlen,
            if_addrs::IfAddr::V6(a) => a.prefixlen,
        };
        Direccion {
            // `eth0:1` es otra dirección de `eth0`.
            iface: i.name.split(':').next().unwrap_or_default().to_string(),
            ip: i.addr.ip(),
            prefijo,
        }
    });
    Ok(dirs.collect())
}

/// Tipo de una interfaz según el kernel: `veth`, `tun`, `vxlan`, el controlador de la
/// tarjeta… Hay que preguntárselo: en sysfs, un túnel GRE y un veth se ven iguales.
fn tipo_de(iface: &str) -> Option<String> {
    const SIOCETHTOOL: libc::c_ulong = 0x8946;
    const ETHTOOL_GDRVINFO: u32 = 3;
    if iface.len() >= libc::IFNAMSIZ {
        return None;
    }
    // `struct ethtool_drvinfo` (196 bytes): la orden y, detrás, el tipo en 32 bytes.
    let mut info = [0u32; 64];
    info[0] = ETHTOOL_GDRVINFO;
    // SAFETY: `ifreq` es una estructura de C de enteros y punteros; a ceros es válida.
    let mut peticion: libc::ifreq = unsafe { std::mem::zeroed() };
    for (destino, c) in peticion.ifr_name.iter_mut().zip(iface.bytes()) {
        *destino = c as libc::c_char;
    }
    peticion.ifr_ifru.ifru_data = info.as_mut_ptr().cast();
    // Sirve cualquier socket; la unit solo permite AF_UNIX y AF_NETLINK.
    let socket = UnixDatagram::unbound().ok()?;
    // SAFETY: el kernel escribe a lo sumo una `ethtool_drvinfo` en `info`, que es mayor y
    // sigue viva; `peticion` es la `ifreq` que espera SIOCETHTOOL.
    if unsafe { libc::ioctl(socket.as_raw_fd(), SIOCETHTOOL as _, &mut peticion) } != 0 {
        return None;
    }
    let tipo: Vec<u8> = info[1..9]
        .iter()
        .flat_map(|v| v.to_ne_bytes())
        .take_while(|b| *b != 0)
        .collect();
    String::from_utf8(tipo).ok().filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn dir(iface: &str, cidr: &str) -> Direccion {
        let (a, p) = cidr.split_once('/').unwrap();
        Direccion {
            iface: iface.into(),
            ip: ip(a),
            prefijo: p.parse().unwrap(),
        }
    }

    /// Imita los puentes de /sys/class/net: (puente, puertos).
    fn sysfs(puentes: &[(&str, &[&str])]) -> tempfile::TempDir {
        let raiz = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(raiz.path().join("eno1")).unwrap();
        for (puente, puertos) in puentes {
            std::fs::create_dir_all(raiz.path().join(puente).join("bridge")).unwrap();
            for p in *puertos {
                std::fs::create_dir_all(raiz.path().join(puente).join("brif").join(p)).unwrap();
            }
            std::fs::create_dir_all(raiz.path().join(puente).join("brif")).unwrap();
        }
        raiz
    }

    fn tipo(iface: &str) -> Option<String> {
        let t = match iface {
            i if i.starts_with("veth") => "veth",
            i if i.starts_with("vnet") => "tun",
            i if i.starts_with("dummy") => "dummy",
            i if i.starts_with("gre") => "gretap",
            i if i.starts_with("vx") => "vxlan",
            i if i.starts_with("en") => "e1000e",
            _ => return None,
        };
        Some(t.into())
    }

    #[test]
    fn loopback_es_interno_sin_haber_leido_nada() {
        let i = Interno::default();
        assert!(i.contiene(ip("127.0.0.1")) && i.contiene(ip("127.9.9.9")));
        assert!(i.contiene(ip("::1")));
        assert!(!i.contiene(ip("1.1.1.1")) && !i.contiene(ip("2606:4700::1111")));
    }

    #[test]
    fn hablar_con_una_direccion_propia_es_interno_pero_con_su_red_no() {
        let mut i = Interno::default();
        let dirs = [
            dir("eno1", "192.168.1.10/24"),
            dir("eno1", "2001:db8::10/64"),
            dir("tailscale0", "100.64.0.5/32"),
        ];
        i.anotar(&dirs, |_| false, Instant::now());
        assert!(i.contiene(ip("192.168.1.10")) && i.contiene(ip("2001:db8::10")));
        assert!(i.contiene(ip("100.64.0.5")));
        assert!(
            !i.contiene(ip("192.168.1.11")),
            "el vecino de la LAN es red"
        );
        assert!(!i.contiene(ip("2001:db8::11")));
        assert!(!i.contiene(ip("100.64.0.6")), "por un túnel, también");
    }

    #[test]
    fn la_red_de_un_puente_de_contenedores_es_interna() {
        let mut i = Interno::default();
        let dirs = [
            dir("docker0", "172.17.0.1/16"),
            dir("docker0", "fd00:17::1/64"),
            dir("docker0", "fe80::42/64"),
            dir("eno1", "192.168.1.10/24"),
        ];
        i.anotar(&dirs, |iface| iface == "docker0", Instant::now());
        assert!(i.contiene(ip("172.17.0.2")) && i.contiene(ip("172.17.255.254")));
        assert!(i.contiene(ip("fd00:17::2")));
        assert!(!i.contiene(ip("172.18.0.2")) && !i.contiene(ip("fd00:18::2")));
        // `fe80::/64` es de TODAS las interfaces: un vecino de la LAN también vive ahí.
        assert!(i.contiene(ip("fe80::42")));
        assert!(!i.contiene(ip("fe80::99")));
    }

    #[test]
    fn un_puente_es_interno_si_todos_sus_puertos_llevan_a_este_equipo() {
        let s = sysfs(&[
            ("docker0", &["veth1", "veth2"]),
            ("virbr0", &["vnet0", "dummy0"]),
            ("vacio", &[]),
            ("lan", &["eno2", "veth3"]),
            ("remoto", &["veth4", "vx1"]),
            ("tunel", &["gre1"]), // se parece a un veth en todo menos en su tipo
            ("raro", &["veth5", "desconocido"]),
        ]);
        let interno = |p| puente_interno(s.path(), p, tipo);
        assert!(interno("docker0") && interno("virbr0"));
        assert!(interno("vacio"), "sin puertos no hay por dónde salir");
        assert!(!interno("lan") && !interno("remoto") && !interno("tunel"));
        assert!(!interno("raro"), "ante la duda, es red");
        assert!(!interno("eno1") && !interno("no-existe"), "no son puentes");
    }

    #[test]
    fn un_puente_que_se_acaba_de_quitar_sigue_siendo_interno_un_momento() {
        // Los últimos bytes de un contenedor se leen cuando su red ya no existe.
        let (mut i, t0) = (Interno::default(), Instant::now());
        i.anotar(&[dir("br-1", "172.20.0.1/16")], |_| true, t0);
        i.anotar(&[], |_| true, t0 + Duration::from_secs(5));
        assert!(i.contiene(ip("172.20.0.7")));
        i.anotar(&[], |_| true, t0 + GRACIA + Duration::from_secs(1));
        assert!(!i.contiene(ip("172.20.0.7")), "pero no para siempre");
    }

    #[test]
    fn un_puente_al_que_le_meten_una_tarjeta_es_red_al_momento() {
        let (mut i, t0) = (Interno::default(), Instant::now());
        let dirs = [dir("br0", "192.168.1.10/24")];
        i.anotar(&dirs, |_| true, t0);
        assert!(i.contiene(ip("192.168.1.50")));
        i.anotar(&dirs, |_| false, t0 + Duration::from_secs(1));
        assert!(!i.contiene(ip("192.168.1.50")));
        assert!(i.contiene(ip("192.168.1.10")), "la propia sí");
    }

    #[test]
    fn se_vuelve_a_mirar_si_cambian_las_interfaces_o_pasa_el_tiempo() {
        let (mut i, t0) = (Interno::default(), Instant::now());
        assert!(i.toca(&["lo", "eno1"], t0), "la primera vez");
        assert!(!i.toca(&["lo", "eno1"], t0 + Duration::from_secs(1)));
        assert!(i.toca(&["lo", "eno1", "docker0"], t0 + Duration::from_secs(2)));
        assert!(!i.toca(&["lo", "eno1", "docker0"], t0 + Duration::from_secs(3)));
        assert!(i.toca(
            &["lo", "eno1", "docker0"],
            t0 + Duration::from_secs(3) + CADA
        ));
    }

    #[test]
    fn un_prefijo_cubre_exactamente_su_red() {
        for (red, prefijo, dentro, fuera) in [
            ("10.0.0.0", 8, "10.255.255.255", "11.0.0.0"),
            ("10.1.2.0", 23, "10.1.3.255", "10.1.4.0"),
            ("10.1.2.3", 32, "10.1.2.3", "10.1.2.2"),
            ("fd00::", 7, "fdff::1", "fe00::1"),
            ("fd00::5", 128, "fd00::5", "fd00::4"),
        ] {
            assert!(
                en_red(ip(dentro), ip(red), prefijo),
                "{dentro} en {red}/{prefijo}"
            );
            assert!(
                !en_red(ip(fuera), ip(red), prefijo),
                "{fuera} en {red}/{prefijo}"
            );
        }
        assert!(en_red(ip("9.9.9.9"), ip("0.0.0.0"), 0));
        assert!(!en_red(ip("::1"), ip("0.0.0.0"), 0), "familias distintas");
    }

    #[test]
    fn lee_las_direcciones_y_los_tipos_de_este_equipo() {
        let dirs = direcciones().unwrap();
        assert!(
            dirs.iter()
                .any(|d| d.iface == "lo" && d.ip == ip("127.0.0.1") && d.prefijo == 8),
            "{dirs:?}"
        );
        assert_eq!(tipo_de("no-existe"), None);
        assert_eq!(tipo_de("un-nombre-demasiado-largo-para-una-interfaz"), None);
        // En cualquier Linux con puentes o tarjetas, alguna dice su tipo.
        let nombres = std::fs::read_dir("/sys/class/net").unwrap();
        for n in nombres.flatten() {
            let n = n.file_name().into_string().unwrap();
            if let Some(t) = tipo_de(&n) {
                assert!(
                    !t.is_empty() && t.chars().all(|c| !c.is_control()),
                    "{n}: {t:?}"
                );
            }
        }
    }
}
