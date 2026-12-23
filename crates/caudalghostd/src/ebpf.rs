use crate::btf::Btf;
use crate::interno::Interno;
use anyhow::Context as _;
use aya::maps::{Array, HashMap as MapaBpf, MapData, MapError};
use aya::programs::{BtfTracePoint, FEntry, FExit};
use caudalghost_core::types::AppRemoteDelta;
use caudalghost_ebpf_common::{FlowKey, TrafficVal};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Cómo se engancha un programa: en un punto de observación del kernel, o a la entrada o a la
/// vuelta de una función.
#[derive(Clone, Copy)]
enum Punto {
    Traza,
    Entrada,
    Vuelta,
}

/// Programas del sensor: (nombre en el objeto BPF, punto del kernel, cómo, ¿imprescindible?).
/// Sin los otros se mide igual, pero falta un dato: se avisa.
///
/// El orden importa: cada `_bis` va detrás de su primera copia (ver el objeto BPF).
const PROGRAMAS: [(&str, &str, Punto, bool); 8] = [
    ("destino_udp4", "udp_sendmsg", Punto::Entrada, false),
    ("destino_udp6", "udpv6_sendmsg", Punto::Entrada, false),
    ("origen_udp", "skb_consume_udp", Punto::Entrada, false),
    ("enviado", "sock_send_length", Punto::Traza, true),
    ("enviado_bis", "sock_send_length", Punto::Traza, true),
    ("recibido", "sock_recv_length", Punto::Traza, true),
    ("recibido_bis", "sock_recv_length", Punto::Traza, true),
    ("lectura_splice", "tcp_splice_read", Punto::Vuelta, false),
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

/// Clave de los bytes que no cupieron en el mapa: se sabe cuántos son, no de quién. Ningún
/// proceso tiene ese número, así que salen como «(desconocido)».
pub const SIN_SITIO: FlowKey = FlowKey {
    tgid: u32::MAX,
    addr: [0; 16],
    family: 0,
    _pad: [0; 3],
};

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
    /// Bytes que no cupieron en los mapas: total desde el arranque y lo ya contado de él.
    sin_sitio: Array<MapData, TrafficVal>,
    sin_sitio_contado: TrafficVal,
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
        for (nombre, funcion, punto, imprescindible) in PROGRAMAS {
            let r = enganchar(&mut ebpf, &btf, nombre, funcion, punto)
                .with_context(|| format!("no pude enganchar {funcion}"));
            match r {
                Err(e) if imprescindible => return Err(e),
                Err(e) => eprintln!("caudalghostd: aviso — {e:#}; se mide sin ese dato"),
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
        let sin_sitio = Array::try_from(tomar("SIN_SITIO")?)?;
        let nombres = MapaBpf::try_from(tomar("NOMBRES")?)?;
        Ok(Self {
            _ebpf: ebpf,
            mapas,
            activo,
            turno: 0,
            sin_sitio,
            sin_sitio_contado: TrafficVal::default(),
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

    /// Lee y vacía el mapa que NO está en uso. Lo que no cupo en él sale con la clave
    /// `SIN_SITIO`.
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
                    // Sigue en el mapa: se leerá en su próximo turno, restando lo mismo.
                    if let Some(ya) = residuo.remove(&k) {
                        self.residuos[quieto].insert(k, ya);
                    }
                    continue;
                }
            };
            let ya = residuo.remove(&k).unwrap_or_default();
            salida.push((k, restar(total, ya)));
            if mapa.remove(&k).is_err() {
                self.residuos[quieto].insert(k, total);
            }
        }
        if let Ok(total) = self.sin_sitio.get(&0, 0) {
            let nuevo = restar(total, self.sin_sitio_contado);
            if nuevo.rx + nuevo.tx > 0 {
                self.sin_sitio_contado = total;
                salida.push((SIN_SITIO, nuevo));
            }
        }
        Ok(salida)
    }

    /// Todo lo que quede, al apagar.
    pub fn vaciar(&mut self) -> anyhow::Result<Vec<(FlowKey, TrafficVal)>> {
        let mut todo = self.drain()?;
        self.cambiar_turno()?;
        // Lo que tarda en terminar quien ya había elegido el mapa anterior.
        std::thread::sleep(std::time::Duration::from_millis(20));
        todo.extend(self.drain()?);
        Ok(todo)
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
    punto: Punto,
) -> anyhow::Result<()> {
    let prog = ebpf
        .program_mut(nombre)
        .with_context(|| format!("programa {nombre} no encontrado en el objeto"))?;
    match punto {
        Punto::Traza => {
            let p: &mut BtfTracePoint = prog.try_into()?;
            p.load(funcion, btf)?;
            p.attach()?;
        }
        Punto::Entrada => {
            let p: &mut FEntry = prog.try_into()?;
            p.load(funcion, btf)?;
            p.attach()?;
        }
        Punto::Vuelta => {
            let p: &mut FExit = prog.try_into()?;
            p.load(funcion, btf)?;
            p.attach()?;
        }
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

/// ¿El otro extremo de este flujo es este mismo equipo?
pub fn es_interno(k: &FlowKey, interno: &Interno) -> bool {
    match flow_ip(k) {
        Some(ip) => interno.contiene(ip),
        // Enviar a `0.0.0.0` es hablar con uno mismo. Familia 0: no se sabe con quién era, y
        // ante la duda no se esconde.
        None => k.family != 0,
    }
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
    fn hablar_con_uno_mismo_es_interno() {
        let interno = Interno::default();
        assert!(es_interno(&k4(1, [127, 0, 0, 1]), &interno));
        assert!(es_interno(&k4(1, [0, 0, 0, 0]), &interno));
        assert!(!es_interno(&k4(1, [1, 1, 1, 1]), &interno));
        // IPv4 dentro de un socket IPv6.
        let mut mapeada = k4(1, [0; 4]);
        mapeada.family = 6;
        mapeada.addr[10..].copy_from_slice(&[0xff, 0xff, 127, 0, 0, 1]);
        assert!(es_interno(&mapeada, &interno));
        // Sin dato no se esconde: se cuenta como red.
        let mut sin_dato = k4(1, [0; 4]);
        sin_dato.family = 0;
        assert!(!es_interno(&sin_dato, &interno));
    }
}
