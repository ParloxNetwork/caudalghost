//! Lo que hace el daemon en cada segundo, separado del arranque para poder probarlo con
//! contadores y horas inventados.

use crate::collector::CounterTracker;
use crate::live::LiveRing;
use crate::pendiente::{candado, Pendiente};
use crate::sensor::Reparto;
use crate::tramos::piso;
use crate::{rollup, storage};
use caudalghost_core::iface::Clase;
use caudalghost_core::types::{IfaceCounters, Sample};
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Mide, y guarda cada minuto. Medir no depende de la base: si está ocupada, llena o dañada,
/// lo medido espera en memoria (`Pendiente`) y las consultas lo ven igual.
pub struct Daemon {
    ruta: PathBuf,
    /// `None` si no se pudo volver a abrir: se intenta en cada minuto.
    conn: Option<Connection>,
    ring: Arc<Mutex<LiveRing>>,
    pendiente: Arc<Mutex<Pendiente>>,
    tracker: CounterTracker,
    /// Clases de interfaz que aún no están en la base.
    clases: BTreeMap<String, Clase>,
    /// Lo último que leyó el sensor, para la próxima muestra en vivo.
    reparto: Reparto,
    fallando: bool,
    olvidados: u64,
}

impl Daemon {
    /// Abre la base (si está dañada, la aparta y empieza otra). `ring` y `pendiente` son lo
    /// que ven las consultas.
    pub fn abrir(
        ruta: &Path,
        ring: Arc<Mutex<LiveRing>>,
        pendiente: Arc<Mutex<Pendiente>>,
    ) -> anyhow::Result<Self> {
        let conn = storage::open_or_recover(ruta)?;
        // Las clases ya conocidas, desde el primer momento (si no se pueden leer, cada
        // interfaz se vuelve a clasificar al verla).
        *candado(&ring).clases_mut() = storage::leer_clases(&conn).unwrap_or_default();
        Ok(Self {
            ruta: ruta.to_path_buf(),
            conn: Some(conn),
            ring,
            pendiente,
            tracker: CounterTracker::default(),
            clases: BTreeMap::new(),
            reparto: Reparto::default(),
            fallando: false,
            olvidados: 0,
        })
    }

    /// Recibe lo que leyó el sensor.
    pub fn ingerir(&mut self, r: Reparto) {
        candado(&self.pendiente).sumar_reparto(&r);
        self.reparto = r;
    }

    /// Una pasada del bucle: lo que se movió desde la anterior va a la vista en vivo y al
    /// minuto en curso; al empezar otro minuto, se guardan los cerrados.
    pub fn tick(&mut self, counters: Vec<IfaceCounters>, ts: i64) {
        self.anotar_clases(&counters);
        let deltas = self.tracker.deltas(&counters);
        let otro_minuto = {
            let mut p = candado(&self.pendiente);
            let otro = p.avanzar(piso(ts, 60));
            p.sumar_ifaces(&deltas);
            otro
        };
        if otro_minuto {
            self.guardar(ts);
        }
        let Reparto { apps, hosts } = std::mem::take(&mut self.reparto);
        candado(&self.ring).push(Sample {
            ts,
            deltas,
            apps,
            flows: hosts,
        });
    }

    /// Anota la clase de las interfaces nuevas (o que cambiaron) al verlas: una que dure
    /// segundos también deja histórico que clasificar. A la base van con su minuto.
    fn anotar_clases(&mut self, counters: &[IfaceCounters]) {
        let mut ring = candado(&self.ring);
        for c in counters {
            if ring.clases_mut().poner(&c.iface, c.clase) {
                self.clases.insert(c.iface.clone(), c.clase);
            }
        }
    }

    /// Guarda los minutos cerrados y hace el mantenimiento. Si no puede, lo dice una vez y
    /// lo vuelve a intentar al minuto siguiente.
    fn guardar(&mut self, now: i64) {
        let r = self.actualizar(now);
        self.olvidados += candado(&self.pendiente).olvidados();
        match r {
            Err(e) if !self.fallando => {
                eprintln!(
                    "caudalghostd: no pude actualizar el histórico ({e:#}); sigo midiendo y \
                     lo reintento cada minuto"
                );
                self.fallando = true;
            }
            Ok(()) if self.fallando => {
                let perdidos = match std::mem::take(&mut self.olvidados) {
                    0 => String::new(),
                    n => format!("; se perdieron {n} minutos, que ya no cabían en memoria"),
                };
                eprintln!("caudalghostd: el histórico está otra vez al día{perdidos}");
                self.fallando = false;
            }
            _ => {}
        }
    }

    fn actualizar(&mut self, now: i64) -> anyhow::Result<()> {
        // En su propia línea: el candado no puede seguir tomado al volcar.
        let denuncia = candado(&self.pendiente).denuncia();
        let motivo = match denuncia {
            Some(motivo) => motivo,
            None => match self.guardar_y_mantener(now) {
                Err(e) if storage::es_corrupcion(&e) => e.to_string(),
                r => return r,
            },
        };
        // Primero se cierra: al hacerlo, SQLite toca sus archivos por el nombre, y después
        // ese nombre es de la nueva.
        self.conn = None;
        self.estrenar(|ruta| storage::reemplazar(ruta, &motivo))?;
        self.volcar()
    }

    fn guardar_y_mantener(&mut self, now: i64) -> anyhow::Result<()> {
        self.volcar()?;
        // Solo con todo guardado: no se agrega una hora a la que le falta un minuto.
        Ok(rollup::maintain(self.conn()?, now)?)
    }

    /// Pasa los minutos cerrados a la base. Un minuto se quita de lo pendiente en el mismo
    /// instante en que queda guardado: ver `pendiente`.
    fn volcar(&mut self) -> anyhow::Result<()> {
        let lote = candado(&self.pendiente).por_guardar();
        if lote.is_empty() && self.clases.is_empty() {
            return Ok(());
        }
        if self.conn.is_none() {
            self.estrenar(storage::open_or_recover)?;
        }
        let tx = storage::preparar(self.conn()?, &lote, &self.clases)?;
        let mut p = candado(&self.pendiente);
        tx.commit()?;
        p.quitar(lote.len());
        drop(p);
        self.clases.clear();
        Ok(())
    }

    /// Pasa a usar otra base. Con el candado tomado, para que ninguna consulta la abra a medio
    /// cambiar ni la confunda con la anterior.
    fn estrenar(
        &mut self,
        abrir: impl FnOnce(&Path) -> anyhow::Result<Connection>,
    ) -> anyhow::Result<()> {
        let mut p = candado(&self.pendiente);
        self.conn = Some(abrir(&self.ruta)?);
        p.base_nueva();
        drop(p);
        // Puede estar vacía: que no le falte la clase de ninguna interfaz conocida.
        self.clases = candado(&self.ring)
            .clases()
            .iter()
            .map(|(iface, clase)| (iface.to_string(), clase))
            .collect();
        Ok(())
    }

    fn conn(&self) -> anyhow::Result<&Connection> {
        self.conn
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("la base no está abierta"))
    }

    /// Al apagar: guarda también el minuto a medias, y con más paciencia, porque no habrá
    /// otra ocasión.
    pub fn terminar(&mut self) -> anyhow::Result<()> {
        candado(&self.pendiente).cerrar();
        if let Some(conn) = &self.conn {
            conn.busy_timeout(Duration::from_secs(5))?;
        }
        self.volcar()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consulta::{con_foto, Foto};
    use caudalghost_core::iface::Clases;
    use caudalghost_core::proto::{AppRow, RemoteRow, TotalRow};
    use caudalghost_core::types::{AppDelta, AppRemoteDelta};

    fn c(iface: &str, rx: u64, tx: u64) -> IfaceCounters {
        IfaceCounters {
            iface: iface.into(),
            rx_bytes: rx,
            tx_bytes: tx,
            clase: Clase::por_nombre(iface),
        }
    }

    /// Un daemon con su base en una carpeta temporal, visto como lo ve una consulta.
    struct Banco {
        dir: tempfile::TempDir,
        d: Daemon,
        ring: Arc<Mutex<LiveRing>>,
        pendiente: Arc<Mutex<Pendiente>>,
    }

    impl Banco {
        fn nuevo() -> Self {
            Self::en(tempfile::tempdir().unwrap())
        }

        fn en(dir: tempfile::TempDir) -> Self {
            let ring = Arc::new(Mutex::new(LiveRing::new(3_600)));
            let pendiente = Arc::new(Mutex::new(Pendiente::default()));
            let ruta = dir.path().join("caudal.db");
            Self {
                d: Daemon::abrir(&ruta, ring.clone(), pendiente.clone()).unwrap(),
                dir,
                ring,
                pendiente,
            }
        }

        fn ruta(&self) -> PathBuf {
            self.dir.path().join("caudal.db")
        }

        fn consulta<T>(&self, f: impl FnOnce(&Foto) -> rusqlite::Result<T>) -> anyhow::Result<T> {
            con_foto(&self.ruta(), &self.pendiente, |foto| Ok(f(foto)?))
        }

        fn total(&self, a: i64, b: i64) -> Vec<TotalRow> {
            self.consulta(|foto| foto.total(a, b, b)).unwrap()
        }

        fn apps(&self, a: i64, b: i64) -> Vec<AppRow> {
            self.consulta(|foto| foto.apps(a, b, b)).unwrap()
        }

        fn hosts(&self, a: i64, b: i64) -> Vec<RemoteRow> {
            self.consulta(|foto| foto.hosts(a, b, None, b)).unwrap()
        }

        /// Lo que hay de verdad en la base, sin lo pendiente.
        fn guardado(&self) -> i64 {
            let conn = storage::abrir_lectura(&self.ruta()).unwrap();
            conn.query_row("SELECT TOTAL(rx) FROM minute_iface", [], |r| {
                r.get::<_, f64>(0)
            })
            .unwrap() as i64
        }

        fn clases_guardadas(&self) -> Clases {
            storage::leer_clases(&storage::abrir_lectura(&self.ruta()).unwrap()).unwrap()
        }
    }

    fn reparto(app: &str, hosts: &[(&str, u64, u64)]) -> Reparto {
        Reparto {
            apps: vec![AppDelta {
                app: app.into(),
                rx: hosts.iter().map(|h| h.1).sum(),
                tx: hosts.iter().map(|h| h.2).sum(),
            }],
            hosts: hosts
                .iter()
                .map(|(host, rx, tx)| AppRemoteDelta {
                    app: app.into(),
                    host: host.to_string(),
                    rx: *rx,
                    tx: *tx,
                })
                .collect(),
        }
    }

    #[test]
    fn guarda_el_minuto_al_cruzar_la_frontera() {
        let mut b = Banco::nuevo();
        b.d.tick(vec![c("eth0", 1_000, 100)], 59); // línea base, delta 0
        b.d.tick(vec![c("eth0", 2_000, 150)], 60); // cruza → guarda el minuto 0
        assert_eq!(b.guardado(), 0);
        b.d.tick(vec![c("eth0", 2_500, 170)], 120); // cruza → guarda el minuto 60
        assert_eq!(b.guardado(), 1_000);
        let filas = b.total(60, 120);
        assert_eq!((filas.len(), filas[0].rx, filas[0].tx), (1, 1_000, 50));
        // Lo que va del minuto en curso también se ve.
        assert_eq!(b.total(60, 121)[0].rx, 1_500);
        // La vista en vivo recibió las tres muestras.
        assert_eq!(candado(&b.ring).ultimos(600, 600).len(), 3);
    }

    #[test]
    fn la_clase_se_conoce_en_cuanto_aparece_la_interfaz_y_se_guarda_con_su_minuto() {
        let mut b = Banco::nuevo();
        let vpn = |clase| IfaceCounters {
            clase,
            ..c("corp0", 0, 0) // el nombre no dice que es una VPN
        };
        b.d.tick(vec![vpn(Clase::Virtual)], 60);
        assert_eq!(candado(&b.ring).clases().de("corp0"), Clase::Virtual);
        // Se desconecta antes de que acabe el minuto: su histórico conserva la clase.
        b.d.tick(vec![c("eth0", 0, 0)], 61);
        b.d.tick(vec![c("eth0", 0, 0)], 120);
        assert_eq!(b.clases_guardadas().de("corp0"), Clase::Virtual);
        // El nombre se reutiliza para otra cosa: se corrige.
        b.d.tick(vec![vpn(Clase::Fisica)], 121);
        b.d.tick(vec![], 180);
        assert_eq!(b.clases_guardadas().de("corp0"), Clase::Fisica);
        // Y se conocen desde el arranque siguiente.
        let b = Banco::en(b.dir);
        assert_eq!(candado(&b.ring).clases().de("corp0"), Clase::Fisica);
    }

    #[test]
    fn al_apagar_no_se_pierde_el_minuto_en_curso() {
        let mut b = Banco::nuevo();
        b.d.tick(vec![c("eth0", 0, 0)], 60);
        b.d.tick(vec![c("eth0", 300, 30)], 61);
        b.d.ingerir(reparto("curl", &[("a.com", 7, 3)]));
        b.d.terminar().unwrap();
        assert_eq!(b.guardado(), 300);
        assert_eq!((b.apps(60, 120)[0].rx, b.apps(60, 120)[0].tx), (7, 3));
        // Arranca otra vez en el mismo minuto: se suma a lo que había.
        let mut b = Banco::en(b.dir);
        b.d.tick(vec![c("eth0", 300, 30)], 70);
        b.d.tick(vec![c("eth0", 350, 30)], 71);
        b.d.tick(vec![c("eth0", 350, 30)], 120);
        assert_eq!(b.guardado(), 350);
    }

    #[test]
    fn lo_del_sensor_llega_a_la_vista_en_vivo_y_al_historico() {
        let mut b = Banco::nuevo();
        b.d.tick(vec![c("eth0", 0, 0)], 60);
        b.d.ingerir(reparto(
            "firefox",
            &[("audio-fa.scdn.co", 100, 10), ("api.scdn.co", 50, 5)],
        ));
        b.d.tick(vec![c("eth0", 0, 0)], 61); // la muestra de este tick lo lleva
        let muestras = candado(&b.ring).ultimos(600, 600);
        let ultima = muestras.last().unwrap();
        assert_eq!(
            (ultima.apps[0].app.as_str(), ultima.apps[0].rx),
            ("firefox", 150)
        );
        // En vivo, el servidor; en el histórico, el sitio.
        assert_eq!(ultima.flows.len(), 2);
        b.d.tick(vec![c("eth0", 0, 0)], 120);
        assert_eq!((b.apps(60, 120)[0].rx, b.apps(60, 120)[0].tx), (150, 15));
        let hosts = b.hosts(60, 120);
        assert_eq!(hosts.len(), 1);
        assert_eq!(
            (hosts[0].host.as_str(), hosts[0].rx, hosts[0].tx),
            ("scdn.co", 150, 15)
        );
    }

    #[test]
    fn si_el_mantenimiento_falla_se_sigue_midiendo_y_guardando() {
        let mut b = Banco::nuevo();
        let otra = storage::open(&b.ruta()).unwrap();
        otra.execute_batch("ALTER TABLE hour_iface RENAME TO escondida;")
            .unwrap();
        for i in 0..5 {
            b.d.tick(vec![c("eth0", i * 100, 0)], (1 + i as i64) * 3_600);
        }
        assert_eq!(b.guardado(), 300);
        assert_eq!(candado(&b.ring).ultimos(9_999_999, 9_999_999).len(), 5);
        // Arreglado, se pone al día solo.
        otra.execute_batch("ALTER TABLE escondida RENAME TO hour_iface;")
            .unwrap();
        b.d.tick(vec![c("eth0", 400, 0)], 6 * 3_600);
        let horas: f64 = otra
            .query_row("SELECT TOTAL(rx) FROM hour_iface", [], |r| r.get(0))
            .unwrap();
        assert_eq!(horas, 400.0);
    }

    #[test]
    fn con_la_base_ocupada_nada_se_pierde_ni_deja_de_verse() {
        let mut b = Banco::nuevo();
        b.d.tick(vec![c("eth0", 0, 0)], 60);
        let otro = storage::open(&b.ruta()).unwrap();
        otro.execute_batch("BEGIN IMMEDIATE").unwrap(); // alguien la tiene tomada
        for i in 1..=5 {
            b.d.tick(vec![c("eth0", i * 100, 0)], 60 + i as i64 * 60);
            assert_eq!(
                b.total(0, 10_000)[0].rx,
                i * 100,
                "se ve aunque no esté guardado"
            );
        }
        assert_eq!(b.guardado(), 0);
        otro.execute_batch("ROLLBACK").unwrap();
        b.d.tick(vec![c("eth0", 600, 0)], 420);
        assert_eq!(b.guardado(), 500, "se guardan todos de una vez");
        assert_eq!(b.total(0, 10_000)[0].rx, 600);
        assert!(candado(&b.pendiente).por_guardar().is_empty());
    }

    #[test]
    fn con_el_disco_lleno_se_sigue_midiendo() {
        let mut b = Banco::nuevo();
        b.d.tick(vec![c("eth0", 0, 0)], 60);
        let limite = |b: &Banco, n: i64| {
            let conn = b.d.conn().unwrap();
            let paginas: i64 = conn
                .query_row("PRAGMA page_count", [], |r| r.get(0))
                .unwrap();
            conn.query_row(
                &format!("PRAGMA max_page_count = {}", paginas + n),
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        };
        limite(&b, 0);
        // Muchas interfaces por minuto, para que hagan falta páginas nuevas.
        let muchas = |rx| (0..400).map(|i| c(&format!("veth{i}"), rx, 0)).collect();
        for i in 1..=6u64 {
            b.d.tick(muchas(i * 10), 60 + i as i64 * 60);
        }
        assert!(b.d.fallando);
        let visto = |b: &Banco| -> u64 { b.total(0, 10_000).iter().map(|f| f.rx).sum() };
        assert_eq!(visto(&b), 400 * 50); // la primera lectura es la línea base
        limite(&b, 100_000);
        b.d.tick(muchas(70), 480);
        assert!(!b.d.fallando);
        assert_eq!(visto(&b), 400 * 60);
        assert_eq!(b.guardado(), 400 * 50);
    }

    #[test]
    fn si_la_base_se_dana_en_marcha_se_aparta_y_se_sigue_en_otra() {
        let mut b = Banco::nuevo();
        b.d.tick(vec![c("eth0", 0, 0), c("corp0", 0, 0)], 60);
        b.d.tick(vec![c("eth0", 100, 0)], 120);
        // El archivo se estropea por debajo.
        let basura = vec![0x5a; std::fs::metadata(b.ruta()).unwrap().len() as usize];
        for sufijo in ["", "-wal"] {
            let ruta = format!("{}{sufijo}", b.ruta().display());
            std::fs::write(ruta, &basura).unwrap();
        }
        b.d.tick(vec![c("eth0", 200, 0)], 180);
        // Quien escribe aún no lo nota (tiene esas páginas en memoria). La primera consulta sí.
        assert!(b.consulta(|foto| foto.total(0, 9_999, 9_999)).is_err());
        b.d.tick(vec![c("eth0", 300, 0)], 240);
        assert!(!b.d.fallando);
        assert_eq!(b.clases_guardadas().de("corp0"), Clase::Virtual);
        let apartada = std::fs::read_dir(b.dir.path()).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".corrupt-")
        });
        assert!(apartada);
        // Lo que aún no se había guardado cuando se supo está en la nueva.
        assert_eq!(b.guardado(), 100);
        assert_eq!(b.total(0, 9_999)[0].rx, 200);
    }

    #[test]
    fn si_no_se_puede_reabrir_se_vuelve_a_intentar() {
        let mut b = Banco::nuevo();
        b.d.tick(vec![c("eth0", 0, 0)], 60);
        b.d.conn = None; // se dañó y no se pudo crear otra
        let ruta = b.ruta();
        std::fs::remove_file(&ruta).unwrap();
        std::fs::create_dir(&ruta).unwrap(); // ni se puede ahora
        for i in 1..=3 {
            b.d.tick(vec![c("eth0", i * 100, 0)], 60 + i as i64 * 60);
        }
        assert!(b.d.fallando);
        std::fs::remove_dir(&ruta).unwrap();
        // Una consulta lenta denuncia la base anterior cuando ya se está usando otra.
        let antes = candado(&b.pendiente).generacion();
        b.d.tick(vec![c("eth0", 400, 0)], 300);
        candado(&b.pendiente).denunciar(antes, "dañada".into());
        assert_eq!(candado(&b.pendiente).denuncia(), None);
        assert_eq!(b.guardado(), 300);
        assert_eq!(b.clases_guardadas().de("eth0"), Clase::Fisica);
    }
}
