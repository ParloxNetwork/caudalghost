//! Lo medido que aún no está en la base: el minuto en curso, y los ya cerrados que no se han
//! podido guardar.
//!
//! Las consultas lo suman a lo guardado, así que un minuto tiene que verse siempre UNA vez
//! mientras pasa de aquí a la base. Lo garantiza el candado de `Pendiente`:
//!
//! - quien guarda confirma su transacción y quita esos minutos de aquí sin soltarlo;
//! - quien lee (`consulta::Foto`) abre la suya y copia lo de aquí sin soltarlo.

use crate::sensor::Reparto;
use crate::storage::{apply_top_n, etld1, HOSTS_POR_APP};
use caudalghost_core::types::IfaceDelta;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Minutos que se conservan en memoria si la base no responde: dos horas.
const TOPE: usize = 120;

/// (interfaz o app, recibido, enviado)
pub type Fila = (String, u64, u64);
/// (app, host, recibido, enviado)
pub type FilaHost = (String, String, u64, u64);

/// Un minuto cerrado, ya reducido a lo que se guarda.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Minuto {
    pub ts: i64,
    pub ifaces: Vec<Fila>,
    pub apps: Vec<Fila>,
    pub hosts: Vec<FilaHost>,
}

/// Lo que va del minuto en curso.
#[derive(Debug, Default, Clone)]
struct EnCurso {
    ts: i64,
    ifaces: HashMap<String, (u64, u64)>,
    apps: HashMap<String, (u64, u64)>,
    /// (app, sitio): los servidores de un mismo dominio se guardan juntos.
    hosts: HashMap<(String, String), (u64, u64)>,
}

impl EnCurso {
    fn vacio(&self) -> bool {
        self.ifaces.is_empty() && self.apps.is_empty() && self.hosts.is_empty()
    }

    fn cerrar(self) -> Minuto {
        let filas = |m: HashMap<String, (u64, u64)>| -> Vec<Fila> {
            m.into_iter().map(|(n, (rx, tx))| (n, rx, tx)).collect()
        };
        Minuto {
            ts: self.ts,
            ifaces: filas(self.ifaces),
            apps: filas(self.apps),
            hosts: apply_top_n(self.hosts, HOSTS_POR_APP),
        }
    }
}

fn sumar<K: std::hash::Hash + Eq>(acc: &mut HashMap<K, (u64, u64)>, k: K, rx: u64, tx: u64) {
    let e = acc.entry(k).or_default();
    e.0 += rx;
    e.1 += tx;
}

/// Ver la descripción del módulo.
#[derive(Debug, Default)]
pub struct Pendiente {
    cerrados: VecDeque<Arc<Minuto>>,
    en_curso: Option<EnCurso>,
    olvidados: u64,
    /// Cuántas veces se ha cambiado de base, y qué daño se ha visto en la actual.
    generacion: u64,
    danada: Option<String>,
}

impl Pendiente {
    /// Se pone en el minuto `ts` y, si no estaba ya en él, cierra el anterior y devuelve
    /// `true`.
    pub fn avanzar(&mut self, ts: i64) -> bool {
        if self.en_curso.as_ref().is_some_and(|m| m.ts == ts) {
            return false;
        }
        self.cerrar();
        self.en_curso = Some(EnCurso {
            ts,
            ..Default::default()
        });
        true
    }

    /// Cierra el minuto en curso.
    pub fn cerrar(&mut self) {
        let Some(m) = self.en_curso.take().filter(|m| !m.vacio()) else {
            return;
        };
        if self.cerrados.len() == TOPE {
            self.cerrados.pop_front();
            self.olvidados += 1;
        }
        self.cerrados.push_back(Arc::new(m.cerrar()));
    }

    pub fn sumar_ifaces(&mut self, deltas: &[IfaceDelta]) {
        if let Some(m) = &mut self.en_curso {
            for d in deltas {
                sumar(&mut m.ifaces, d.iface.clone(), d.rx, d.tx);
            }
        }
    }

    pub fn sumar_reparto(&mut self, r: &Reparto) {
        if let Some(m) = &mut self.en_curso {
            for a in &r.apps {
                sumar(&mut m.apps, a.app.clone(), a.rx, a.tx);
            }
            for h in &r.hosts {
                sumar(&mut m.hosts, (h.app.clone(), etld1(&h.host)), h.rx, h.tx);
            }
        }
    }

    /// Los minutos cerrados, del más viejo al más nuevo.
    pub fn por_guardar(&self) -> Vec<Arc<Minuto>> {
        self.cerrados.iter().cloned().collect()
    }

    /// Los `n` primeros ya están en la base.
    pub fn quitar(&mut self, n: usize) {
        self.cerrados.drain(..n);
    }

    /// Todo lo que no está en la base, con el minuto en curso.
    pub fn copiar(&self) -> Vec<Arc<Minuto>> {
        let mut v = self.por_guardar();
        if let Some(m) = self.en_curso.clone().filter(|m| !m.vacio()) {
            v.push(Arc::new(m.cerrar()));
        }
        v
    }

    /// Minutos que no cupieron en la espera y se perdieron, desde la última vez.
    pub fn olvidados(&mut self) -> u64 {
        std::mem::take(&mut self.olvidados)
    }

    /// Qué base se está usando. Cambia si se aparta por estar dañada.
    pub fn generacion(&self) -> u64 {
        self.generacion
    }

    /// Una consulta encontró dañada la base de esa generación. Quien escribe puede no notarlo
    /// nunca: trabaja con las páginas que ya tiene en memoria.
    pub fn denunciar(&mut self, generacion: u64, motivo: String) {
        if generacion == self.generacion {
            self.danada = Some(motivo);
        }
    }

    pub fn denuncia(&mut self) -> Option<String> {
        self.danada.take()
    }

    /// Se empieza a usar otra base: lo que se dijera de la anterior ya no vale.
    pub fn base_nueva(&mut self) {
        self.generacion += 1;
        self.danada = None;
    }
}

/// Toma un candado aunque otro hilo muriera con él: una consulta que falla no debe parar la
/// medición.
pub fn candado<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use caudalghost_core::types::{AppDelta, AppRemoteDelta};

    fn iface(iface: &str, rx: u64, tx: u64) -> IfaceDelta {
        IfaceDelta {
            iface: iface.into(),
            rx,
            tx,
        }
    }

    fn reparto(app: &str, hosts: &[(&str, u64)]) -> Reparto {
        Reparto {
            apps: vec![AppDelta {
                app: app.into(),
                rx: hosts.iter().map(|h| h.1).sum(),
                tx: 0,
            }],
            hosts: hosts
                .iter()
                .map(|(h, rx)| AppRemoteDelta {
                    app: app.into(),
                    host: h.to_string(),
                    rx: *rx,
                    tx: 0,
                })
                .collect(),
        }
    }

    #[test]
    fn un_minuto_se_cierra_al_empezar_el_siguiente() {
        let mut p = Pendiente::default();
        assert!(p.avanzar(60));
        p.sumar_ifaces(&[iface("eth0", 10, 1), iface("wg0", 5, 0)]);
        assert!(!p.avanzar(60), "sigue siendo el mismo");
        p.sumar_ifaces(&[iface("eth0", 20, 2)]);
        p.sumar_reparto(&reparto("firefox", &[("a.scdn.co", 7), ("b.scdn.co", 3)]));
        assert!(p.por_guardar().is_empty(), "aún en curso");
        assert!(p.avanzar(120));
        let cerrados = p.por_guardar();
        assert_eq!(cerrados.len(), 1);
        let m = &cerrados[0];
        assert_eq!(m.ts, 60);
        let mut ifaces = m.ifaces.clone();
        ifaces.sort();
        assert_eq!(ifaces, [("eth0".into(), 30, 3), ("wg0".into(), 5, 0)]);
        assert_eq!(m.apps, [("firefox".into(), 10, 0)]);
        // Los hosts se guardan por sitio, no por servidor.
        assert_eq!(m.hosts, [("firefox".into(), "scdn.co".into(), 10, 0)]);
    }

    #[test]
    fn lo_que_se_ve_incluye_el_minuto_en_curso() {
        let mut p = Pendiente::default();
        p.avanzar(60);
        p.sumar_ifaces(&[iface("eth0", 10, 1)]);
        p.avanzar(120);
        p.sumar_ifaces(&[iface("eth0", 5, 0)]);
        let vistos: Vec<_> = p.copiar().iter().map(|m| (m.ts, m.ifaces[0].1)).collect();
        assert_eq!(vistos, [(60, 10), (120, 5)]);
        // Copiar no cambia nada.
        assert_eq!(p.por_guardar().len(), 1);
        p.quitar(1);
        assert_eq!(p.copiar().len(), 1, "queda el que está en curso");
    }

    #[test]
    fn un_minuto_sin_datos_no_ocupa() {
        let mut p = Pendiente::default();
        for ts in [60, 120, 180] {
            p.avanzar(ts);
        }
        assert!(p.por_guardar().is_empty() && p.copiar().is_empty());
    }

    #[test]
    fn si_la_base_no_vuelve_se_olvida_lo_mas_viejo_y_se_sabe_cuanto() {
        let mut p = Pendiente::default();
        for i in 0..(TOPE as i64 + 6) {
            p.avanzar(i * 60);
            p.sumar_ifaces(&[iface("eth0", 1, 0)]);
        }
        let v = p.por_guardar();
        assert_eq!(v.len(), TOPE);
        assert_eq!(v[0].ts, 5 * 60, "quedan los últimos");
        assert_eq!(p.olvidados(), 5);
        assert_eq!(p.olvidados(), 0, "se informa una vez");
    }

    #[test]
    fn una_denuncia_sobre_la_base_anterior_no_cuenta() {
        let mut p = Pendiente::default();
        let antes = p.generacion();
        p.denunciar(antes, "dañada".into());
        assert_eq!(p.denuncia().as_deref(), Some("dañada"));
        assert_eq!(p.denuncia(), None, "se atiende una vez");
        p.base_nueva();
        // Una consulta lenta termina cuando ya se cambió: la base nueva está sana.
        p.denunciar(antes, "dañada".into());
        assert_eq!(p.denuncia(), None);
    }

    #[test]
    fn cerrar_guarda_lo_que_iba_del_minuto() {
        let mut p = Pendiente::default();
        p.avanzar(60);
        p.sumar_ifaces(&[iface("eth0", 1, 0)]);
        p.cerrar();
        assert_eq!(p.por_guardar().len(), 1);
        p.cerrar();
        assert_eq!(p.por_guardar().len(), 1, "cerrar dos veces no lo repite");
        // Y se puede seguir: el mismo minuto se reabre.
        assert!(p.avanzar(60));
        p.sumar_ifaces(&[iface("eth0", 2, 0)]);
        assert_eq!(p.copiar().len(), 2);
    }
}
