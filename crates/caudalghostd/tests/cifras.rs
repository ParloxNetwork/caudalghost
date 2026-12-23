//! Conservación: lo que se guarda es lo que se lee, una sola vez.
//!
//! Se simulan 130 días de tráfico cuya suma se conoce, se corre el mantenimiento real
//! (agregación y poda) y se exige que cada consulta devuelva la cifra exacta.

use caudalghost_core::iface::Clase;
use caudalghost_core::proto::Bucket;
use caudalghostd::consulta::Foto;
use caudalghostd::pendiente::Minuto;
use caudalghostd::{rollup, storage};
use rusqlite::Connection;
use std::path::Path;
use std::sync::Arc;

const HORA: i64 = 3_600;
const DIA: i64 = 86_400;
/// 2026-12-23 17:23:00 UTC.
const NOW: i64 = 1_798_046_580;
const PASO: i64 = 1_800;

struct Azar(u64);
impl Azar {
    fn hasta(&mut self, n: i64) -> i64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as i64) % n
    }
}

/// Lo que de verdad pasó: (ts, interfaz, rx, tx).
type Verdad = Vec<(i64, &'static str, u64, u64)>;

/// 130 días con Wi-Fi, una VPN que viaja dentro del Wi-Fi, y tráfico interno.
fn escenario() -> (Connection, Verdad) {
    let conn = storage::open(Path::new(":memory:")).unwrap();
    let (mut azar, mut verdad) = (Azar(3), Verdad::new());
    let txn = conn.unchecked_transaction().unwrap();
    let mut ts = (NOW - 130 * DIA) / 60 * 60 + 900; // la última cae en la hora en curso
    while ts < NOW - 60 {
        let vpn = azar.hasta(1_000) as u64;
        let filas = [
            (
                "wlp2s0",
                vpn + 1 + azar.hasta(5_000) as u64,
                1 + azar.hasta(900) as u64,
            ),
            ("wg0", vpn, vpn / 3),
            ("lo", 7_000_000, 7_000_000),
        ];
        for (iface, rx, tx) in filas {
            txn.execute(
                "INSERT INTO minute_iface VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![ts, iface, rx, tx],
            )
            .unwrap();
            verdad.push((ts, iface, rx, tx));
        }
        ts += PASO / 60 * 60;
    }
    txn.commit().unwrap();
    rollup::maintain(&conn, NOW).unwrap();
    (conn, verdad)
}

fn suma_real(v: &Verdad, a: i64, b: i64) -> (u64, u64) {
    v.iter()
        .filter(|(ts, i, _, _)| *i == "wlp2s0" && *ts >= a && *ts < b)
        .fold((0, 0), |(r, t), (_, _, rx, tx)| (r + rx, t + tx))
}

fn guardar(conn: &Connection, minuto: Minuto, clases: &[(&str, Clase)]) {
    let clases = clases.iter().map(|(i, c)| (i.to_string(), *c)).collect();
    storage::preparar(conn, &[Arc::new(minuto)], &clases)
        .unwrap()
        .commit()
        .unwrap();
}

fn total(conn: &Connection, a: i64, b: i64) -> (u64, u64) {
    let filas = Foto::sola(conn).total(a, b, NOW).unwrap();
    storage::leer_clases(conn).unwrap().total(&filas)
}

fn serie(conn: &Connection, a: i64, b: i64, cubo: Bucket) -> (u64, u64) {
    let clases = storage::leer_clases(conn).unwrap();
    Foto::sola(conn)
        .serie(a, b, cubo, &clases, NOW)
        .unwrap()
        .iter()
        .fold((0, 0), |(r, t), p| (r + p.rx, t + p.tx))
}

#[test]
fn el_total_y_la_serie_dan_la_cifra_exacta_en_cualquier_rango() {
    let (conn, verdad) = escenario();
    let mut azar = Azar(11);
    for _ in 0..60 {
        // Cortes en hora exacta, de hoy hasta 130 días atrás: cruzan minutos y horas.
        let a = (NOW - azar.hasta(130 * DIA)) / HORA * HORA;
        let b = (a + HORA + azar.hasta(NOW - a)) / HORA * HORA;
        let real = suma_real(&verdad, a, b);
        assert_eq!(total(&conn, a, b), real, "total de [{a}, {b})");
        assert_eq!(
            serie(&conn, a, b, Bucket::Hour),
            real,
            "serie de [{a}, {b})"
        );
    }
}

#[test]
fn dias_seguidos_suman_lo_mismo_que_el_rango_entero() {
    let (conn, verdad) = escenario();
    // Días locales de Ecuador: cortan a las 05:00 UTC.
    let hoy = NOW / DIA * DIA + 5 * HORA;
    let ini = hoy - 125 * DIA;
    let mut acumulado = (0, 0);
    for d in 0..125 {
        let (rx, tx) = total(&conn, ini + d * DIA, ini + (d + 1) * DIA);
        acumulado = (acumulado.0 + rx, acumulado.1 + tx);
    }
    assert_eq!(acumulado, suma_real(&verdad, ini, hoy));
    assert_eq!(acumulado, total(&conn, ini, hoy));
}

#[test]
fn la_serie_de_un_anio_incluye_la_hora_en_curso() {
    let (conn, verdad) = escenario();
    let hora_en_curso = NOW / HORA * HORA;
    assert_ne!(
        suma_real(&verdad, hora_en_curso, NOW),
        (0, 0),
        "el escenario debe cubrirla"
    );
    let a = NOW - 365 * DIA;
    assert_eq!(
        serie(&conn, a, NOW, Bucket::Day),
        suma_real(&verdad, a, NOW)
    );
    assert_eq!(total(&conn, a, NOW), suma_real(&verdad, a, NOW));
}

#[test]
fn el_histograma_de_un_dia_viejo_de_hosts_es_de_ese_dia() {
    // Los hosts guardan 90 días de detalle por hora; más atrás solo queda el día UTC.
    // Un host distinto cada día permite ver de qué día salió la respuesta.
    let conn = storage::open(Path::new(":memory:")).unwrap();
    let hoy = NOW / DIA * DIA;
    for d in 1..=120 {
        let mediodia_local = hoy - d * DIA + 17 * HORA; // 12:00 en Ecuador
        let host = ("app".into(), format!("dia-{d}.example"), 100 + d as u64, 1);
        let minuto = Minuto {
            ts: mediodia_local,
            hosts: vec![host],
            ..Default::default()
        };
        guardar(&conn, minuto, &[]);
    }
    rollup::maintain(&conn, NOW).unwrap();
    for d in [2, 30, 89, 95, 110, 119] {
        let ini = hoy - d * DIA + 5 * HORA;
        let filas = Foto::sola(&conn).hosts(ini, ini + DIA, None, NOW).unwrap();
        let filas: Vec<_> = filas.iter().map(|f| (f.host.clone(), f.rx)).collect();
        assert_eq!(
            filas,
            [(format!("dia-{d}.example"), 100 + d as u64)],
            "hosts de hace {d} días"
        );
    }
}

#[test]
fn la_clase_guardada_manda_sobre_el_nombre() {
    let conn = storage::open(Path::new(":memory:")).unwrap();
    // `lan0` es una tarjeta renombrada; `eth0`, el veth de un contenedor.
    let minuto = Minuto {
        ts: NOW - 600,
        ifaces: vec![("lan0".into(), 10, 1), ("eth0".into(), 500, 50)],
        ..Default::default()
    };
    let clases = [("lan0", Clase::Fisica), ("eth0", Clase::Virtual)];
    guardar(&conn, minuto, &clases);
    assert_eq!(total(&conn, NOW - HORA, NOW), (10, 1));
    assert_eq!(serie(&conn, NOW - HORA, NOW, Bucket::Hour), (10, 1));
    // Si cambia de clase, se actualiza en vez de duplicarse.
    guardar(&conn, Minuto::default(), &[("eth0", Clase::Fisica)]);
    assert_eq!(
        storage::leer_clases(&conn).unwrap().de("eth0"),
        Clase::Fisica
    );
    assert_eq!(total(&conn, NOW - HORA, NOW), (510, 51));
}

#[test]
fn una_base_anterior_a_las_clases_sigue_abriendo() {
    let dir = tempfile::tempdir().unwrap();
    let ruta = dir.path().join("vieja.db");
    let conn = storage::open(&ruta).unwrap();
    conn.execute_batch("DROP TABLE iface_clase;").unwrap(); // como la dejaba la 0.8.2
    conn.execute_batch(&format!(
        "INSERT INTO minute_iface VALUES ({ts}, 'wlp2s0', 10, 1);
         INSERT INTO minute_iface VALUES ({ts}, 'lo', 9, 9);",
        ts = NOW - 600
    ))
    .unwrap();
    drop(conn);
    let conn = storage::open(&ruta).unwrap();
    assert_eq!(total(&conn, NOW - HORA, NOW), (10, 1));
}
