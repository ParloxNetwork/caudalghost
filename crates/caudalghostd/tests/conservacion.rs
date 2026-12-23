//! Pase lo que pase con el reloj, con la base y con el propio daemon, cada byte medido se
//! cuenta una vez: ni desaparece ni se repite.
//!
//! Se corre el daemon de verdad con tráfico inventado, se le hacen toda clase de faenas y se
//! compara lo que responde con lo que de verdad pasó.

use caudalghost_core::iface::Clase;
use caudalghost_core::proto::Bucket;
use caudalghost_core::types::{AppDelta, AppRemoteDelta, IfaceCounters};
use caudalghostd::consulta::con_foto;
use caudalghostd::daemon::Daemon;
use caudalghostd::live::LiveRing;
use caudalghostd::pendiente::Pendiente;
use caudalghostd::sensor::Reparto;
use caudalghostd::storage;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const HORA: i64 = 3_600;
const DIA: i64 = 86_400;
const IFACES: [&str; 3] = ["eth0", "wg0", "lo"];
const APPS: [&str; 3] = ["firefox", "curl", "torrent"];

struct Azar(u64);
impl Azar {
    fn hasta(&mut self, n: i64) -> i64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as i64) % n
    }
    /// Pasa `n` de cada 1.000 veces.
    fn milesimas(&mut self, n: i64) -> bool {
        self.hasta(1_000) < n
    }
}

/// (minuto, nombre) → (recibido, enviado)
type Verdad = BTreeMap<(i64, String), (u64, u64)>;

fn sumar(v: &mut Verdad, minuto: i64, nombre: &str, rx: u64, tx: u64) {
    let e = v.entry((minuto, nombre.to_string())).or_default();
    e.0 += rx;
    e.1 += tx;
}

fn suma(v: &Verdad, nombre: &str, a: i64, b: i64) -> (u64, u64) {
    v.iter()
        .filter(|((ts, n), _)| n == nombre && *ts >= a && *ts < b)
        .fold((0, 0), |(r, t), (_, (rx, tx))| (r + rx, t + tx))
}

struct Mundo {
    dir: tempfile::TempDir,
    d: Daemon,
    pendiente: Arc<Mutex<Pendiente>>,
    reloj: i64,
    azar: Azar,
    contadores: [(u64, u64); 3],
    /// La primera lectura tras arrancar solo sirve de línea base.
    con_base: bool,
    /// Minutos que el sensor estará sin decir nada (nadie usa la red, o no pudo cargar).
    sin_sensor: i64,
    ifaces: Verdad,
    apps: Verdad,
}

fn arrancar(ruta: &std::path::Path) -> (Daemon, Arc<Mutex<Pendiente>>) {
    let pendiente = Arc::new(Mutex::new(Pendiente::default()));
    let ring = Arc::new(Mutex::new(LiveRing::new(10)));
    let d = Daemon::abrir(ruta, ring, pendiente.clone()).unwrap();
    (d, pendiente)
}

impl Mundo {
    fn nuevo(semilla: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (d, pendiente) = arrancar(&dir.path().join("c.db"));
        Self {
            dir,
            d,
            pendiente,
            reloj: 1_798_000_000,
            azar: Azar(semilla),
            contadores: [(0, 0); 3],
            con_base: false,
            sin_sensor: 0,
            ifaces: Verdad::new(),
            apps: Verdad::new(),
        }
    }

    fn ruta(&self) -> PathBuf {
        self.dir.path().join("c.db")
    }

    fn tick(&mut self) {
        let minuto = self.reloj - self.reloj.rem_euclid(60);
        let mut lectura = vec![];
        for (i, iface) in IFACES.iter().enumerate() {
            let (rx, tx) = (self.azar.hasta(9_000) as u64, self.azar.hasta(900) as u64);
            let c = &mut self.contadores[i];
            *c = (c.0 + rx, c.1 + tx);
            if self.con_base {
                sumar(&mut self.ifaces, minuto, iface, rx, tx);
            }
            lectura.push(IfaceCounters {
                iface: iface.to_string(),
                rx_bytes: c.0,
                tx_bytes: c.1,
                clase: Clase::por_nombre(iface),
            });
        }
        self.con_base = true;
        self.d.tick(lectura, self.reloj);
        if self.sin_sensor > 0 {
            self.sin_sensor -= 1;
            return;
        }
        // El sensor: unas apps con unos cuantos hosts cada una.
        let mut r = Reparto::default();
        for app in APPS {
            let (mut rx, mut tx) = (0, 0);
            for _ in 0..self.azar.hasta(4) {
                let h = AppRemoteDelta {
                    app: app.into(),
                    host: format!("s{}.sitio{}.com", self.azar.hasta(9), self.azar.hasta(200)),
                    rx: self.azar.hasta(5_000) as u64,
                    tx: self.azar.hasta(500) as u64,
                };
                (rx, tx) = (rx + h.rx, tx + h.tx);
                r.hosts.push(h);
            }
            r.apps.push(AppDelta {
                app: app.into(),
                rx,
                tx,
            });
            sumar(&mut self.apps, minuto, app, rx, tx);
        }
        self.d.ingerir(r);
    }

    /// Reinicio ordenado, o de golpe: entonces se pierde lo que no estaba guardado, y nada
    /// más.
    fn reiniciar(&mut self, de_golpe: bool) {
        if de_golpe {
            for m in self.pendiente.lock().unwrap().copiar() {
                for (verdad, filas) in [(&mut self.ifaces, &m.ifaces), (&mut self.apps, &m.apps)] {
                    for (n, rx, tx) in filas {
                        let e = verdad.entry((m.ts, n.clone())).or_default();
                        *e = (e.0 - rx, e.1 - tx);
                    }
                }
            }
        } else {
            self.d.terminar().unwrap();
        }
        (self.d, self.pendiente) = arrancar(&self.ruta());
        self.con_base = false;
    }

    /// Hace fallar (o deja de hacer fallar) la mitad de una escritura.
    fn romper(&self, si: bool) {
        let otra = storage::open(&self.ruta()).unwrap();
        otra.execute_batch(if si {
            "CREATE TRIGGER falla BEFORE INSERT ON minute_app
               BEGIN SELECT RAISE(ABORT, 'faena'); END;"
        } else {
            "DROP TRIGGER falla;"
        })
        .unwrap();
    }

    /// Todo lo que se puede preguntar de `[a, b)` tiene que dar la cifra exacta.
    fn comprobar(&self, a: i64, b: i64, que: &str) {
        con_foto(&self.ruta(), &self.pendiente, |foto| {
            let total = foto.total(a, b, self.reloj)?;
            for iface in IFACES {
                let fila = total.iter().find(|f| f.iface == iface);
                let medido = fila.map_or((0, 0), |f| (f.rx, f.tx));
                assert_eq!(medido, suma(&self.ifaces, iface, a, b), "{iface}, {que}");
            }
            let clases = Default::default();
            let serie = foto.serie(a, b, Bucket::Day, &clases, self.reloj)?;
            let serie = serie.iter().fold((0, 0), |s, p| (s.0 + p.rx, s.1 + p.tx));
            assert_eq!(serie, suma(&self.ifaces, "eth0", a, b), "serie, {que}");
            let apps = foto.apps(a, b, self.reloj)?;
            for app in APPS {
                let fila = apps.iter().find(|f| f.app == app);
                let medido = fila.map_or((0, 0), |f| (f.rx, f.tx));
                let real = suma(&self.apps, app, a, b);
                assert_eq!(medido, real, "{app}, {que}");
                // Los hosts de una app suman lo de la app, aunque algunos vayan a «(otros)».
                let hosts = foto.hosts(a, b, Some(app), self.reloj)?;
                let hosts = hosts.iter().fold((0, 0), |s, h| (s.0 + h.rx, s.1 + h.tx));
                assert_eq!(hosts, real, "hosts de {app}, {que}");
            }
            Ok(())
        })
        .unwrap();
    }
}

fn faenas(semilla: u64) {
    let mut m = Mundo::nuevo(semilla);
    let (mut rota, mut en_el_futuro) = (0, None);
    for paso in 0..2_500 {
        // Casi siempre pasa un minuto; a veces, unos segundos.
        m.reloj += if m.azar.milesimas(150) { 7 } else { 60 };
        if m.azar.milesimas(12) {
            m.reloj += m.azar.hasta(6 * HORA) - 3 * HORA; // corrección de hora
        }
        match en_el_futuro {
            None if m.azar.milesimas(3) => {
                // Alguien pone mal la fecha. Casi siempre se da cuenta enseguida; a veces
                // tarda horas, y lo de antes de verdad parece viejo.
                let tarda = if m.azar.milesimas(700) { 40 } else { 600 };
                let salto = [8, 100, 900][m.azar.hasta(3) as usize] * DIA;
                en_el_futuro = Some((paso + 1 + m.azar.hasta(tarda) as i32, salto));
                m.reloj += salto;
            }
            Some((fin, salto)) if paso >= fin => {
                m.reloj -= salto;
                en_el_futuro = None;
            }
            _ => {}
        }
        if m.azar.milesimas(3) {
            m.sin_sensor = m.azar.hasta(500);
        }
        if rota == 0 && m.azar.milesimas(15) {
            rota = 1 + m.azar.hasta(20);
            m.romper(true);
        }
        m.tick();
        if rota > 0 {
            rota -= 1;
            if rota == 0 {
                m.romper(false);
            }
        } else if m.azar.milesimas(12) {
            let de_golpe = m.azar.milesimas(500);
            m.reiniciar(de_golpe);
            if en_el_futuro.is_none() {
                m.reloj += m.azar.hasta(12) * DIA; // el equipo estuvo apagado unos días
            }
        }
        if paso % 25 == 0 {
            m.comprobar(0, i64::MAX, "todo");
            // Días UTC enteros, de cualquier antigüedad: exactos en todas las capas.
            let hoy = m.reloj / DIA * DIA;
            let a = hoy - m.azar.hasta(400) * DIA;
            let b = a + (1 + m.azar.hasta(60)) * DIA;
            m.comprobar(a, b, &format!("paso {paso}, [{a}, {b}) a las {}", m.reloj));
            // Y lo reciente, al minuto; o a la hora o al día, si ya se borró el detalle.
            let conn = storage::abrir_lectura(&m.ruta()).unwrap();
            let podado = |capas| storage::leer_marcas(&conn, capas).unwrap();
            let podado = [
                podado(&storage::IFACE_FAMILY.capas),
                podado(&storage::REMOTE_CAPAS),
            ];
            let a = m.reloj - m.azar.hasta(DIA);
            let grano = if podado.iter().any(|p| a < p.sin_horas) {
                DIA
            } else if podado.iter().any(|p| a < p.sin_minutos) {
                HORA
            } else {
                1
            };
            let (a, b) = (a / grano * grano, a + 1 + m.azar.hasta(DIA));
            let b = (b + grano - 1) / grano * grano;
            m.comprobar(a, b, &format!("paso {paso}, reciente [{a}, {b})"));
        }
    }
    // El escenario tiene que haber dado de sí: meses de datos, y parte ya podada.
    let (primero, ultimo) = (
        m.apps.keys().next().unwrap().0,
        m.apps.keys().last().unwrap().0,
    );
    assert!(ultimo - primero > 100 * DIA, "demasiado corto");
    let conn = storage::abrir_lectura(&m.ruta()).unwrap();
    let queda: i64 = conn
        .query_row("SELECT MIN(ts) FROM minute_iface", [], |r| r.get(0))
        .unwrap();
    assert!(queda > primero, "no se ha podado nada");
}

#[test]
fn con_todo_en_contra_no_falta_ni_sobra_un_byte_1() {
    faenas(1);
}

#[test]
fn con_todo_en_contra_no_falta_ni_sobra_un_byte_2() {
    faenas(20_261_223);
}

#[test]
fn con_todo_en_contra_no_falta_ni_sobra_un_byte_3() {
    faenas(107);
}

#[test]
fn quien_consulta_mientras_se_guarda_no_ve_huecos_ni_repeticiones() {
    let mut m = Mundo::nuevo(5);
    m.tick();
    let (antes, despues) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let fin = Arc::new(AtomicBool::new(false));
    let lectores: Vec<_> = (0..3)
        .map(|_| {
            let (ruta, pendiente) = (m.ruta(), m.pendiente.clone());
            let (antes, despues, fin) = (antes.clone(), despues.clone(), fin.clone());
            std::thread::spawn(move || {
                let mut consultas = 0;
                while !fin.load(Ordering::SeqCst) {
                    let minimo = despues.load(Ordering::SeqCst);
                    let visto: u64 = con_foto(&ruta, &pendiente, |foto| {
                        Ok(foto.total(0, i64::MAX, 1_798_000_000)?)
                    })
                    .unwrap()
                    .iter()
                    .map(|f| f.rx)
                    .sum();
                    let maximo = antes.load(Ordering::SeqCst);
                    assert!(
                        (minimo..=maximo).contains(&visto),
                        "visto {visto}, medido entre {minimo} y {maximo}"
                    );
                    consultas += 1;
                }
                consultas
            })
        })
        .collect();
    for _ in 0..1_500 {
        m.reloj += 60; // cada tick cierra un minuto y lo guarda
                       // Lo que va a sumar este tick, dicho antes; lo sumado, después.
        let azar = Azar(m.azar.0);
        let previo: u64 = m.contadores.iter().map(|c| c.0).sum();
        let mut ensayo = azar;
        let extra: u64 = (0..3)
            .map(|_| {
                let rx = ensayo.hasta(9_000) as u64;
                ensayo.hasta(900);
                rx
            })
            .sum();
        let base = 0;
        antes.store(previo + extra - base, Ordering::SeqCst);
        m.tick();
        despues.store(m.ifaces.values().map(|v| v.0).sum(), Ordering::SeqCst);
    }
    fin.store(true, Ordering::SeqCst);
    let consultas: u32 = lectores.into_iter().map(|h| h.join().unwrap()).sum();
    assert!(
        consultas > 200,
        "solo {consultas} consultas: no prueba nada"
    );
}
