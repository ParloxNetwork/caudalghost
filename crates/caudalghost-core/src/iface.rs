//! Qué interfaces suman en el total de red. Regla ÚNICA para el daemon, la CLI, la
//! TUI y la GUI: así el mismo rango da la misma cifra en todas las pantallas.
//!
//! Un mismo byte puede verse en varias interfaces: con una VPN pasa por `wg0` y otra
//! vez, cifrado, por la tarjeta física; el de un contenedor pasa por su `veth`, por el
//! puente y por la física. Sumarlas todas lo cuenta dos o tres veces. Por eso el total
//! es solo lo que cruza las interfaces físicas.

use crate::proto::TotalRow;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Nombre fijo del loopback en Linux.
pub const LOOPBACK: &str = "lo";

/// Clase de una interfaz de red. El orden es el de las listas: primero las físicas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Clase {
    /// Tiene un dispositivo detrás: Ethernet, Wi-Fi, módem, USB, virtio.
    Fisica,
    /// La crea el software: VPN, puentes, veth, Docker, VLAN, bond.
    Virtual,
    /// Tráfico interno del equipo: nunca sale a la red.
    Loopback,
}

impl Clase {
    /// Clase según el kernel: `/sys/class/net/<iface>` es un enlace, y el de las
    /// interfaces creadas por software cae bajo `devices/virtual/`. `None` si la
    /// interfaz no está (o no es un enlace, como en un sysfs de pruebas).
    pub fn en_sysfs(sysfs_net: &Path, iface: &str) -> Option<Self> {
        let destino = std::fs::read_link(sysfs_net.join(iface)).ok()?;
        Some(if iface == LOOPBACK {
            Clase::Loopback
        } else if destino.components().any(|c| c.as_os_str() == "virtual") {
            Clase::Virtual
        } else {
            Clase::Fisica
        })
    }

    /// Respaldo cuando no hay dato del kernel (p. ej. histórico de una interfaz que ya
    /// no existe, anterior a que se guardara su clase): las tarjetas físicas se llaman
    /// `en*`, `eth*`, `wl*`, `ww*`, `ib*` o `usb*`; el resto lo crea el software.
    pub fn por_nombre(iface: &str) -> Self {
        const FISICAS: [&str; 6] = ["en", "eth", "wl", "ww", "ib", "usb"];
        if iface == LOOPBACK {
            Clase::Loopback
        } else if FISICAS.iter().any(|p| iface.starts_with(p)) && !iface.contains(['.', '@', ':']) {
            Clase::Fisica
        } else {
            // Incluye las VLAN (`eth0.10`): su tráfico ya pasa por la física.
            Clase::Virtual
        }
    }

    /// Texto estable para la base y los formatos de máquina.
    pub fn clave(self) -> &'static str {
        match self {
            Clase::Fisica => "fisica",
            Clase::Virtual => "virtual",
            Clase::Loopback => "loopback",
        }
    }

    /// Inversa de `clave`.
    pub fn de_clave(s: &str) -> Option<Self> {
        [Clase::Fisica, Clase::Virtual, Clase::Loopback]
            .into_iter()
            .find(|c| c.clave() == s)
    }
}

/// Clases conocidas por nombre de interfaz.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Clases(BTreeMap<String, Clase>);

impl Clases {
    /// Registra la clase de una interfaz. `true` si es nueva o cambió.
    pub fn poner(&mut self, iface: &str, clase: Clase) -> bool {
        if self.0.get(iface) == Some(&clase) {
            return false;
        }
        self.0.insert(iface.to_string(), clase);
        true
    }

    /// Clase de `iface`: la conocida o, si falta, la deducida por el nombre.
    pub fn de(&self, iface: &str) -> Clase {
        self.0
            .get(iface)
            .copied()
            .unwrap_or_else(|| Clase::por_nombre(iface))
    }

    /// Todas las conocidas, con su clase.
    pub fn iter(&self) -> impl Iterator<Item = (&str, Clase)> {
        self.0.iter().map(|(iface, clase)| (iface.as_str(), *clase))
    }

    /// De las interfaces dadas, las que suman en el total: las físicas. Si la máquina no
    /// tiene ninguna (p. ej. un contenedor, donde `eth0` es un veth), todas menos el
    /// loopback.
    pub fn cuentan<'a>(&self, ifaces: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
        let (fisicas, resto): (BTreeSet<&str>, BTreeSet<&str>) = ifaces
            .into_iter()
            .filter(|i| self.de(i) != Clase::Loopback)
            .partition(|i| self.de(i) == Clase::Fisica);
        // Aunque en este rango no aparezca ninguna: basta con que la máquina la tenga.
        let hay_fisicas = !fisicas.is_empty() || self.0.values().any(|c| *c == Clase::Fisica);
        let suman = if hay_fisicas { fisicas } else { resto };
        suman.into_iter().map(str::to_string).collect()
    }

    /// Total de red (rx, tx) de unas filas por interfaz.
    pub fn total(&self, filas: &[TotalRow]) -> (u64, u64) {
        let suman = self.cuentan(filas.iter().map(|f| f.iface.as_str()));
        filas
            .iter()
            .filter(|f| suman.contains(&f.iface))
            .fold((0, 0), |(rx, tx), f| (rx + f.rx, tx + f.tx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn fila(iface: &str, rx: u64, tx: u64) -> TotalRow {
        TotalRow {
            iface: iface.into(),
            rx,
            tx,
        }
    }

    /// Imita /sys/class/net: enlaces a devices/pci… (física) o devices/virtual/….
    fn sysfs(ifaces: &[(&str, &str)]) -> tempfile::TempDir {
        let raiz = tempfile::tempdir().unwrap();
        let net = raiz.path().join("class/net");
        std::fs::create_dir_all(&net).unwrap();
        for (nombre, donde) in ifaces {
            symlink(
                format!("../../devices/{donde}/net/{nombre}"),
                net.join(nombre),
            )
            .unwrap();
        }
        raiz
    }

    #[test]
    fn el_kernel_dice_si_es_fisica_o_virtual_aunque_el_nombre_engane() {
        let raiz = sysfs(&[
            ("lan0", "pci0000:00/0000:03:00.0"), // física renombrada por el usuario
            ("eth0", "virtual"),                 // veth de un contenedor
            ("wg0", "virtual"),
            ("lo", "virtual"),
        ]);
        let net = raiz.path().join("class/net");
        assert_eq!(Clase::en_sysfs(&net, "lan0"), Some(Clase::Fisica));
        assert_eq!(Clase::en_sysfs(&net, "eth0"), Some(Clase::Virtual));
        assert_eq!(Clase::en_sysfs(&net, "wg0"), Some(Clase::Virtual));
        assert_eq!(Clase::en_sysfs(&net, "lo"), Some(Clase::Loopback));
        assert_eq!(Clase::en_sysfs(&net, "ya-no-existe"), None);
    }

    #[test]
    fn un_nombre_con_virtual_en_la_ruta_fisica_no_confunde() {
        // El componente debe ser exactamente `virtual`, no un nombre que lo contenga.
        let raiz = sysfs(&[("enp3s0", "pci0000:00/virtualidad.0")]);
        let net = raiz.path().join("class/net");
        assert_eq!(Clase::en_sysfs(&net, "enp3s0"), Some(Clase::Fisica));
    }

    #[test]
    fn por_nombre_reconoce_las_familias_habituales() {
        for f in [
            "enp3s0",
            "eno1",
            "enxaaf1dccad350",
            "eth0",
            "wlp2s0",
            "wlan0",
            "wwan0",
            "usb0",
            "ib0",
        ] {
            assert_eq!(Clase::por_nombre(f), Clase::Fisica, "{f}");
        }
        for v in [
            "wg0",
            "tun0",
            "tailscale0",
            "docker0",
            "br-3f2a",
            "vethab12",
            "virbr0",
            "vnet3",
            "bond0",
            "eth0.10",
            "eth0@if5",
        ] {
            assert_eq!(Clase::por_nombre(v), Clase::Virtual, "{v}");
        }
        assert_eq!(Clase::por_nombre("lo"), Clase::Loopback);
    }

    #[test]
    fn clave_va_y_vuelve() {
        for c in [Clase::Fisica, Clase::Virtual, Clase::Loopback] {
            assert_eq!(Clase::de_clave(c.clave()), Some(c));
            // La misma palabra en la base, en el protocolo y en los formatos de máquina.
            assert_eq!(
                serde_json::to_string(&c).unwrap(),
                format!("\"{}\"", c.clave())
            );
        }
        assert_eq!(Clase::de_clave("otra"), None);
    }

    #[test]
    fn poner_avisa_solo_si_es_nueva_o_cambia() {
        let mut c = Clases::default();
        assert!(c.poner("lan0", Clase::Fisica));
        assert!(!c.poner("lan0", Clase::Fisica));
        assert!(c.poner("lan0", Clase::Virtual));
        assert_eq!(c.de("lan0"), Clase::Virtual);
        assert_eq!(c.de("wlp2s0"), Clase::Fisica); // sin dato: por el nombre
    }

    #[test]
    fn una_vpn_no_duplica_el_total() {
        // 100 por la VPN, que salen cifrados como 105 por el Wi-Fi: pasaron 105, no 205.
        let filas = [
            fila("wlp2s0", 105, 11),
            fila("wg0", 100, 10),
            fila("lo", 40, 40),
        ];
        assert_eq!(Clases::default().total(&filas), (105, 11));
    }

    #[test]
    fn dos_fisicas_si_se_suman() {
        let filas = [fila("wlp2s0", 10, 1), fila("enp3s0", 5, 2)];
        assert_eq!(Clases::default().total(&filas), (15, 3));
    }

    #[test]
    fn sin_fisicas_cuenta_todo_menos_el_loopback() {
        // Contenedor: su eth0 es un veth. Un total de 0 sería mentira.
        let mut c = Clases::default();
        c.poner("eth0", Clase::Virtual);
        let filas = [fila("eth0", 70, 7), fila("lo", 9, 9)];
        assert_eq!(c.total(&filas), (70, 7));
    }

    #[test]
    fn si_la_maquina_tiene_una_fisica_un_rango_solo_con_vpn_no_cuenta() {
        // La regla mira la máquina, no el rango: si cambiara de un rango a otro, la suma
        // de los días no daría el total.
        let mut c = Clases::default();
        c.poner("wlp2s0", Clase::Fisica);
        assert_eq!(c.total(&[fila("wg0", 100, 10)]), (0, 0));
    }

    #[test]
    fn solo_loopback_no_es_trafico_de_red() {
        assert_eq!(Clases::default().total(&[fila("lo", 9, 9)]), (0, 0));
        assert_eq!(Clases::default().total(&[]), (0, 0));
    }

    #[test]
    fn cuentan_devuelve_los_nombres_que_suman() {
        let c = Clases::default();
        let v: Vec<String> = c
            .cuentan(["wlp2s0", "wg0", "lo", "enp3s0"])
            .into_iter()
            .collect();
        assert_eq!(v, ["enp3s0", "wlp2s0"]);
    }
}
