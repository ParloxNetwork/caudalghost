//! De los contadores del kernel a «esta app habló tanto con este host».

use crate::appmap::AppCache;
use crate::ebpf::{self, EbpfEngine};
use crate::interno::Interno;
use crate::resolve::{self, Nombres, ResolvedResolver};
use caudalghost_core::types::{AppDelta, AppRemoteDelta};
use caudalghost_ebpf_common::{FlowKey, TrafficVal};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Tráfico de red leído de una vez: por app, y el mismo repartido por (app, host).
#[derive(Debug, Default)]
pub struct Reparto {
    pub apps: Vec<AppDelta>,
    pub hosts: Vec<AppRemoteDelta>,
}

/// Decide de quién es cada flujo y con quién habla.
#[derive(Default)]
struct Atribucion {
    proc: PathBuf,
    apps: AppCache,
    nombres: Nombres,
    interno: Interno,
    /// Solo para la prueba del sensor, que mueve los datos por loopback.
    contar_interno: bool,
}

impl Atribucion {
    /// `nombre` es el que el kernel vio en un proceso que quizá ya terminó; `dns`, el último
    /// dominio que alguien pidió para una IP.
    fn repartir(
        &mut self,
        leido: Vec<(FlowKey, TrafficVal)>,
        nombre: impl Fn(u32) -> Option<String>,
        dns: impl Fn(IpAddr) -> Option<String>,
    ) -> Reparto {
        let red: Vec<_> = leido
            .into_iter()
            .filter(|(k, _)| self.contar_interno || !ebpf::es_interno(k, &self.interno))
            .collect();
        let ahora = resolve::segundos();
        let hosts = ebpf::aggregate_by_app_remote(
            &red,
            &mut |tgid| self.apps.get(&self.proc, tgid, || nombre(tgid)),
            &mut |k| {
                ebpf::flow_ip(k)
                    .and_then(|ip| self.nombres.de(k.tgid, ip, ahora, &dns))
                    .unwrap_or_else(|| ebpf::flow_host_label(k))
            },
        );
        let vivos: HashSet<u32> = red.iter().map(|(k, _)| k.tgid).collect();
        self.apps.retain(&vivos);
        // Las apps salen de sumar sus hosts: así las dos listas no pueden discrepar.
        let mut apps: HashMap<&str, (u64, u64)> = HashMap::new();
        for h in &hosts {
            let e = apps.entry(&h.app).or_default();
            e.0 += h.rx;
            e.1 += h.tx;
        }
        let apps = apps
            .into_iter()
            .map(|(app, (rx, tx))| AppDelta {
                app: app.to_string(),
                rx,
                tx,
            })
            .collect();
        Reparto { apps, hosts }
    }
}

/// El sensor en marcha.
pub struct Sensor {
    motor: EbpfEngine,
    dns: ResolvedResolver,
    atribucion: Atribucion,
    /// En un paso se cambia de mapa y en el siguiente, cuando ya nadie escribe en el
    /// anterior, se lee y se vacía.
    toca_leer: bool,
    aviso_sin_sitio: Option<Instant>,
}

impl Sensor {
    /// Falla sin privilegios (CAP_BPF y CAP_PERFMON) o sin BTF: el daemon sigue midiendo
    /// solo por interfaz.
    pub fn arrancar(contar_interno: bool) -> anyhow::Result<Self> {
        Ok(Self {
            motor: EbpfEngine::load()?,
            dns: ResolvedResolver::start(),
            atribucion: Atribucion {
                proc: "/proc".into(),
                contar_interno,
                ..Default::default()
            },
            toca_leer: false,
            aviso_sin_sitio: None,
        })
    }

    /// Un paso por tick. `ifaces` son las interfaces que hay ahora.
    pub fn paso(&mut self, sysfs: &Path, ifaces: &[&str]) -> anyhow::Result<Option<Reparto>> {
        self.atribucion
            .interno
            .refrescar(sysfs, ifaces, Instant::now());
        self.toca_leer = !self.toca_leer;
        if self.toca_leer {
            self.motor.cambiar_turno()?;
            return Ok(None);
        }
        let leido = self.motor.drain()?;
        Ok(Some(self.repartir(leido)))
    }

    /// Lo que quede por leer, al apagar.
    pub fn ultimo(&mut self) -> anyhow::Result<Reparto> {
        let leido = self.motor.vaciar()?;
        Ok(self.repartir(leido))
    }

    fn repartir(&mut self, leido: Vec<(FlowKey, TrafficVal)>) -> Reparto {
        let lleno = leido.iter().any(|(k, _)| *k == ebpf::SIN_SITIO);
        let reciente = |t: Instant| t.elapsed() < Duration::from_secs(3_600);
        if lleno && !self.aviso_sin_sitio.is_some_and(reciente) {
            eprintln!(
                "caudalghostd: demasiadas conexiones a la vez para el sensor; las que no \
                 caben se cuentan como «(desconocido)»"
            );
            self.aviso_sin_sitio = Some(Instant::now());
        }
        let Self { motor, dns, .. } = self;
        self.atribucion
            .repartir(leido, |tgid| motor.nombre(tgid), |ip| dns.lookup(ip))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    fn flujo(tgid: u32, ip: &str, rx: u64, tx: u64) -> (FlowKey, TrafficVal) {
        let mut k = FlowKey {
            tgid,
            ..Default::default()
        };
        match ip.parse().unwrap() {
            IpAddr::V4(a) => {
                k.family = 4;
                k.addr[..4].copy_from_slice(&a.octets());
            }
            IpAddr::V6(a) => {
                k.family = 6;
                k.addr = a.octets();
            }
        }
        (k, TrafficVal { rx, tx })
    }

    fn proc_con(procesos: &[(u32, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (pid, comm) in procesos {
            let p = d.path().join(pid.to_string());
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("comm"), comm).unwrap();
        }
        d
    }

    fn atribucion(proc: &tempfile::TempDir) -> Atribucion {
        Atribucion {
            proc: proc.path().into(),
            ..Default::default()
        }
    }

    /// (app, host, rx, tx), en orden.
    fn hosts(r: &Reparto) -> Vec<(&str, &str, u64, u64)> {
        let mut v: Vec<_> = r
            .hosts
            .iter()
            .map(|f| (f.app.as_str(), f.host.as_str(), f.rx, f.tx))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn lo_interno_no_cuenta_ni_en_apps_ni_en_hosts() {
        let proc = proc_con(&[(1, "firefox"), (2, "postgres")]);
        let mut a = atribucion(&proc);
        let leido = vec![
            flujo(1, "1.1.1.1", 100, 10),
            flujo(1, "127.0.0.1", 5_000, 5_000),
            flujo(2, "127.0.0.1", 7_000, 7_000),
        ];
        let r = a.repartir(leido.clone(), |_| None, |_| None);
        assert_eq!(hosts(&r), [("firefox", "1.1.1.1", 100, 10)]);
        assert_eq!(r.apps.len(), 1, "postgres no usó la red: {:?}", r.apps);
        assert_eq!((r.apps[0].rx, r.apps[0].tx), (100, 10));
        // La prueba del sensor trabaja en loopback: necesita verlo.
        a.contar_interno = true;
        let r = a.repartir(leido, |_| None, |_| None);
        assert_eq!(r.apps.len(), 2);
    }

    #[test]
    fn apps_y_hosts_suman_lo_mismo() {
        let proc = proc_con(&[(1, "firefox"), (2, "firefox"), (3, "curl")]);
        let leido = vec![
            flujo(1, "1.1.1.1", 1, 2),
            flujo(2, "1.1.1.1", 3, 4),
            flujo(2, "2606:4700::1111", 5, 6),
            flujo(3, "9.9.9.9", 7, 8),
            (crate::ebpf::SIN_SITIO, TrafficVal { rx: 9, tx: 10 }),
        ];
        let r = atribucion(&proc).repartir(leido, |_| None, |_| None);
        for app in ["firefox", "curl", "(desconocido)"] {
            let de_app = r.apps.iter().find(|a| a.app == app).unwrap();
            let de_hosts = r
                .hosts
                .iter()
                .filter(|h| h.app == app)
                .fold((0, 0), |(rx, tx), h| (rx + h.rx, tx + h.tx));
            assert_eq!((de_app.rx, de_app.tx), de_hosts, "{app}");
        }
        // Lo que no cupo en el mapa no se pierde: no se sabe de quién era.
        assert!(hosts(&r).contains(&("(desconocido)", "(sin nombre)", 9, 10)));
    }

    #[test]
    fn el_host_sale_con_su_nombre_y_el_proceso_muerto_con_el_del_kernel() {
        let proc = proc_con(&[(1, "firefox")]);
        let mut a = atribucion(&proc);
        let dns = |ip: IpAddr| (ip.to_string() == "1.2.3.4").then(|| "ejemplo.com".to_string());
        let kernel = |tgid| (tgid == 7).then(|| "wget".to_string());
        let leido = vec![flujo(1, "1.2.3.4", 1, 1), flujo(7, "5.6.7.8", 2, 2)];
        let r = a.repartir(leido, kernel, dns);
        assert_eq!(
            hosts(&r),
            [("firefox", "ejemplo.com", 1, 1), ("wget", "5.6.7.8", 2, 2)]
        );
        // El DNS ya caducó, pero la conversación sigue: mismo nombre.
        let r = a.repartir(vec![flujo(1, "1.2.3.4", 1, 1)], |_| None, |_| None);
        assert_eq!(hosts(&r), [("firefox", "ejemplo.com", 1, 1)]);
    }
}
