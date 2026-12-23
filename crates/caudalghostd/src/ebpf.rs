use crate::btf::Btf;
use crate::resolve::HostResolver;
use anyhow::Context as _;
use aya::maps::{Array, HashMap as MapaBpf, MapData, MapError};
use aya::programs::{FEntry, FExit};
use caudalghost_core::types::{AppDelta, AppRemoteDelta};
use caudalghost_ebpf_common::{FlowKey, TrafficVal};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Programas del sensor: (nombre en el objeto BPF, función del kernel, ¿a la vuelta?,
/// ¿imprescindible?). Sin IPv6 o sin `splice` se mide el resto, y se avisa.
const PROGRAMAS: [(&str, &str, bool, bool); 6] = [
    ("envio_ipv4", "inet_sendmsg", true, true),
    ("lectura_ipv4", "inet_recvmsg", true, true),
    ("lectura_udp", "skb_consume_udp", false, true),
    ("envio_ipv6", "inet6_sendmsg", true, false),
    ("lectura_ipv6", "inet6_recvmsg", true, false),
    ("lectura_splice", "tcp_splice_read", true, false),
];

/// Posiciones que el sensor necesita del kernel: (global del objeto BPF, estructura, campo).
const POSICIONES: [(&str, &str, &str); 9] = [
    ("SOCKET_SK", "socket", "sk"),
    ("SK_PROTOCOLO", "sock", "sk_protocol"),
    ("SK_FAMILIA", "sock_common", "skc_family"),
    ("SK_DADDR", "sock_common", "skc_daddr"),
    ("SK_V6_DADDR", "sock_common", "skc_v6_daddr"),
    ("MSG_NOMBRE", "msghdr", "msg_name"),
    ("SKB_LARGO", "sk_buff", "len"),
    ("SKB_CABEZA", "sk_buff", "head"),
    ("SKB_RED", "sk_buff", "network_header"),
];

type Mapa = MapaBpf<MapData, FlowKey, TrafficVal>;

/// Motor eBPF: mantiene vivos los programas y recoge lo que cuentan.
pub struct EbpfEngine {
    // se conserva para que los programas sigan enganchados
    _ebpf: aya::Ebpf,
    /// Los dos mapas que se turnan (ver el objeto BPF).
    mapas: [Mapa; 2],
    activo: Array<MapData, u32>,
    /// Cuál se está escribiendo.
    turno: usize,
    perdidos: Array<MapData, u64>,
    perdidos_vistos: u64,
    nombres: MapaBpf<MapData, u32, [u8; 16]>,
    /// Lo ya contado de claves que no se pudieron borrar: se resta la próxima vez.
    residuos: [HashMap<FlowKey, TrafficVal>; 2],
}

impl EbpfEngine {
    /// Carga el objeto BPF embebido y engancha sus programas. Falla sin privilegios
    /// (CAP_BPF+CAP_PERFMON) o sin BTF — el llamador degrada honesto.
    pub fn load() -> anyhow::Result<Self> {
        let btf = std::fs::read("/sys/kernel/btf/vmlinux").context("no pude leer el BTF")?;
        let btf = Btf::leer(&btf)?;
        let posiciones = POSICIONES
            .iter()
            .map(|(global, estructura, campo)| Ok((*global, btf.posicion(estructura, campo)?)))
            .collect::<anyhow::Result<Vec<(&str, u32)>>>()?;
        let mut cargador = aya::EbpfLoader::new();
        for (global, pos) in &posiciones {
            cargador.set_global(global, pos, true);
        }
        let mut ebpf = cargador.load(aya::include_bytes_aligned!(concat!(
            env!("OUT_DIR"),
            "/bpf"
        )))?;
        let btf = aya::Btf::from_sys_fs()?;
        for (nombre, funcion, a_la_vuelta, imprescindible) in PROGRAMAS {
            let r = enganchar(&mut ebpf, &btf, nombre, funcion, a_la_vuelta)
                .with_context(|| format!("no pude enganchar {funcion}"));
            match r {
                Err(e) if imprescindible => return Err(e),
                Err(e) => eprintln!("caudalghostd: aviso — {e:#}; ese tráfico no se atribuirá"),
                Ok(()) => {}
            }
        }
        let mut tomar = |nombre: &str| {
            ebpf.take_map(nombre)
                .with_context(|| format!("mapa {nombre} no encontrado"))
        };
        let mapas = [
            MapaBpf::try_from(tomar("TRAFICO_A")?)?,
            MapaBpf::try_from(tomar("TRAFICO_B")?)?,
        ];
        let activo = Array::try_from(tomar("ACTIVO")?)?;
        let perdidos = Array::try_from(tomar("PERDIDOS")?)?;
        let nombres = MapaBpf::try_from(tomar("NOMBRES")?)?;
        Ok(Self {
            _ebpf: ebpf,
            mapas,
            activo,
            turno: 0,
            perdidos,
            perdidos_vistos: 0,
            nombres,
            residuos: Default::default(),
        })
    }

    /// Manda los próximos bytes al otro mapa. Hay que llamarla antes de `drain`, con al
    /// menos un tick de por medio: así, cuando se lee, ya nadie escribe en él.
    pub fn cambiar_turno(&mut self) -> anyhow::Result<()> {
        let nuevo = 1 - self.turno;
        self.activo.set(0, nuevo as u32, 0)?;
        self.turno = nuevo;
        Ok(())
    }

    /// Lee y vacía el mapa que NO está en uso.
    pub fn drain(&mut self) -> anyhow::Result<Vec<(FlowKey, TrafficVal)>> {
        let quieto = 1 - self.turno;
        let mapa = &mut self.mapas[quieto];
        let claves: Vec<FlowKey> = mapa.keys().collect::<Result<_, _>>()?;
        let mut residuo = std::mem::take(&mut self.residuos[quieto]);
        let mut salida = Vec::with_capacity(claves.len());
        for k in claves {
            let total = match mapa.get(&k, 0) {
                Ok(v) => v,
                Err(MapError::KeyNotFound) => continue,
                Err(e) => {
                    eprintln!("caudalghostd: no pude leer un flujo del sensor: {e}");
                    continue; // sigue en el mapa: se leerá en su próximo turno
                }
            };
            let ya = residuo.remove(&k).unwrap_or_default();
            salida.push((k, restar(total, ya)));
            if mapa.remove(&k).is_err() {
                self.residuos[quieto].insert(k, total);
            }
        }
        Ok(salida)
    }

    /// Bytes que no cupieron en el mapa desde la última vez.
    pub fn perdidos(&mut self) -> u64 {
        let total = self.perdidos.get(&0, 0).unwrap_or(self.perdidos_vistos);
        let nuevos = total.saturating_sub(self.perdidos_vistos);
        self.perdidos_vistos = total;
        nuevos
    }

    /// Nombre con el que el kernel vio a un proceso, aunque ya haya terminado.
    pub fn nombre(&self, tgid: u32) -> Option<String> {
        let b = self.nombres.get(&tgid, 0).ok()?;
        let fin = b.iter().position(|c| *c == 0).unwrap_or(b.len());
        Some(String::from_utf8_lossy(&b[..fin]).into_owned()).filter(|s| !s.is_empty())
    }
}

fn enganchar(
    ebpf: &mut aya::Ebpf,
    btf: &aya::Btf,
    nombre: &str,
    funcion: &str,
    a_la_vuelta: bool,
) -> anyhow::Result<()> {
    let prog = ebpf
        .program_mut(nombre)
        .with_context(|| format!("programa {nombre} no encontrado en el objeto"))?;
    if a_la_vuelta {
        let p: &mut FExit = prog.try_into()?;
        p.load(funcion, btf)?;
        p.attach()?;
    } else {
        let p: &mut FEntry = prog.try_into()?;
        p.load(funcion, btf)?;
        p.attach()?;
    }
    Ok(())
}

/// `total` menos lo que ya se contó.
fn restar(total: TrafficVal, ya: TrafficVal) -> TrafficVal {
    TrafficVal {
        rx: total.rx.saturating_sub(ya.rx),
        tx: total.tx.saturating_sub(ya.tx),
    }
}

/// Colapsa los contadores por-tgid en deltas por-app (función pura, testeable).
pub fn aggregate_by_app(
    drained: &[(FlowKey, TrafficVal)],
    resolve: &mut impl FnMut(u32) -> String,
) -> Vec<AppDelta> {
    let mut acc: HashMap<String, (u64, u64)> = HashMap::new();
    for (k, v) in drained {
        let e = acc.entry(resolve(k.tgid)).or_default();
        e.0 += v.rx;
        e.1 += v.tx;
    }
    acc.into_iter()
        .map(|(app, (rx, tx))| AppDelta { app, rx, tx })
        .collect()
}

/// IP del remoto de una clave, si se capturó una dirección válida (no comodín).
pub fn flow_ip(k: &FlowKey) -> Option<IpAddr> {
    match k.family {
        4 => {
            let o = [k.addr[0], k.addr[1], k.addr[2], k.addr[3]];
            if o == [0, 0, 0, 0] {
                None
            } else {
                Some(IpAddr::V4(Ipv4Addr::from(o)))
            }
        }
        6 => {
            let ip = Ipv6Addr::from(k.addr);
            if ip.is_unspecified() {
                None
            } else {
                // `::ffff:1.2.3.4` es 1.2.3.4: un socket IPv6 que habla con una IPv4.
                Some(ip.to_canonical())
            }
        }
        _ => None,
    }
}

/// Etiqueta legible del remoto de una clave: la IP, o "(sin nombre)" cuando no
/// se capturó destino (family 0) o es la dirección comodín (UDP no-connected).
pub fn flow_host_label(k: &FlowKey) -> String {
    match flow_ip(k) {
        Some(ip) => ip.to_string(),
        None => "(sin nombre)".to_string(),
    }
}

/// Etiqueta del remoto usando el resolver; si no hay nombre, cae a la IP cruda.
pub fn host_label_with(k: &FlowKey, resolver: &dyn HostResolver) -> String {
    flow_ip(k)
        .and_then(|ip| resolver.lookup(ip))
        .unwrap_or_else(|| flow_host_label(k))
}

/// Colapsa los flujos por-(tgid,ip) en deltas por (app, host). Función pura.
/// `resolve_host` se inyecta para permitir el resolver real (Plan 2) o IP cruda.
pub fn aggregate_by_app_remote(
    drained: &[(FlowKey, TrafficVal)],
    resolve_app: &mut impl FnMut(u32) -> String,
    resolve_host: &mut impl FnMut(&FlowKey) -> String,
) -> Vec<AppRemoteDelta> {
    let mut acc: HashMap<(String, String), (u64, u64)> = HashMap::new();
    for (k, v) in drained {
        let e = acc
            .entry((resolve_app(k.tgid), resolve_host(k)))
            .or_default();
        e.0 += v.rx;
        e.1 += v.tx;
    }
    acc.into_iter()
        .map(|((app, host), (rx, tx))| AppRemoteDelta { app, host, rx, tx })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k4(tgid: u32, ip: [u8; 4]) -> FlowKey {
        let mut k = FlowKey {
            tgid,
            addr: [0; 16],
            family: 4,
            _pad: [0; 3],
        };
        k.addr[0..4].copy_from_slice(&ip);
        k
    }

    #[test]
    fn host_label_v4_v6_y_sin_nombre() {
        assert_eq!(flow_host_label(&k4(1, [1, 2, 3, 4])), "1.2.3.4");
        let k0 = FlowKey {
            tgid: 1,
            addr: [0; 16],
            family: 0,
            _pad: [0; 3],
        };
        assert_eq!(flow_host_label(&k0), "(sin nombre)");
        assert_eq!(flow_host_label(&k4(1, [0, 0, 0, 0])), "(sin nombre)"); // UDP no-conn
        let mut k6 = FlowKey {
            tgid: 1,
            addr: [0; 16],
            family: 6,
            _pad: [0; 3],
        };
        k6.addr = [0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        assert_eq!(flow_host_label(&k6), "2001:db8::1");
    }

    #[test]
    fn agrega_por_app_y_host() {
        let drained = vec![
            (k4(100, [1, 1, 1, 1]), TrafficVal { rx: 10, tx: 1 }),
            (k4(101, [1, 1, 1, 1]), TrafficVal { rx: 5, tx: 0 }),
            (k4(100, [8, 8, 8, 8]), TrafficVal { rx: 2, tx: 2 }),
        ];
        let mut rapp = |tgid: u32| {
            if (100..=101).contains(&tgid) {
                "firefox".to_string()
            } else {
                "x".into()
            }
        };
        let mut rhost = |k: &FlowKey| flow_host_label(k);
        let mut out = aggregate_by_app_remote(&drained, &mut rapp, &mut rhost);
        out.sort_by(|a, b| {
            (a.app.as_str(), a.host.as_str()).cmp(&(b.app.as_str(), b.host.as_str()))
        });
        assert_eq!(out.len(), 2);
        assert_eq!(
            (out[0].host.as_str(), out[0].rx, out[0].tx),
            ("1.1.1.1", 15, 1)
        );
        assert_eq!(
            (out[1].host.as_str(), out[1].rx, out[1].tx),
            ("8.8.8.8", 2, 2)
        );
    }

    #[test]
    fn host_label_with_usa_resolver_y_cae_a_ip() {
        use crate::resolve::HostResolver;
        struct FakeResolver;
        impl HostResolver for FakeResolver {
            fn lookup(&self, ip: std::net::IpAddr) -> Option<String> {
                if ip.to_string() == "1.2.3.4" {
                    Some("ejemplo.com".into())
                } else {
                    None
                }
            }
        }
        let conocido = k4(1, [1, 2, 3, 4]);
        let desconocido = k4(1, [9, 9, 9, 9]);
        assert_eq!(host_label_with(&conocido, &FakeResolver), "ejemplo.com");
        assert_eq!(host_label_with(&desconocido, &FakeResolver), "9.9.9.9"); // cae a IP cruda
        let sin = FlowKey {
            tgid: 1,
            addr: [0; 16],
            family: 0,
            _pad: [0; 3],
        };
        assert_eq!(host_label_with(&sin, &FakeResolver), "(sin nombre)");
    }

    #[test]
    fn agrega_tgids_de_la_misma_app() {
        let f = |tgid: u32| FlowKey {
            tgid,
            addr: [0; 16],
            family: 0,
            _pad: [0; 3],
        };
        let drained = vec![
            (f(100), TrafficVal { rx: 10, tx: 1 }),
            (f(101), TrafficVal { rx: 20, tx: 2 }), // otro proceso de firefox
            (f(200), TrafficVal { rx: 5, tx: 5 }),
        ];
        let mut resolver = |tgid: u32| -> String {
            match tgid {
                100 | 101 => "firefox".into(),
                _ => "curl".into(),
            }
        };
        let mut apps = aggregate_by_app(&drained, &mut resolver);
        apps.sort_by(|a, b| a.app.cmp(&b.app));
        assert_eq!(apps.len(), 2);
        assert_eq!(
            (apps[0].app.as_str(), apps[0].rx, apps[0].tx),
            ("curl", 5, 5)
        );
        assert_eq!(
            (apps[1].app.as_str(), apps[1].rx, apps[1].tx),
            ("firefox", 30, 3)
        );
    }
}
