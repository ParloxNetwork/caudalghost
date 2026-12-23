//! Mantenimiento de la base: agrega minutos en horas y horas en días, y poda lo que pasa de
//! su retención.

use crate::storage::{
    leer_marcas, meta_get, meta_set, poner_hosts, APP_FAMILY, IFACE_FAMILY, REMOTE_CAPAS,
};
use crate::tramos::{piso, Capas, Nivel, DIA, HORA};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::HashMap;

/// Para borrar hay que fiarse de la hora: se piden seis horas registradas en el último mes.
const MINUTOS_CREIBLES: i64 = 6 * 60;
const VENTANA_CREIBLE: i64 = 30 * DIA;

/// Mantenimiento periódico.
///
/// Cada cubo (una hora, un día) se agrega UNA vez, cuando termina, y la marca de su capa pasa
/// a decirlo en la misma transacción. Las marcas nunca retroceden: lo que llegue después para
/// un cubo ya agregado lo suma quien guarda (`storage::preparar`). Así da igual que el reloj
/// salte, que el daemon muera a mitad o que la base esté ocupada un rato.
///
/// El orden importa: los días salen de las horas, y solo se borra lo que ya está agregado.
pub fn maintain(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    for fam in [&IFACE_FAMILY, &APP_FAMILY] {
        let dim = fam.dim;
        for n in fam.capas.niveles() {
            agregar(conn, &n, now, |tx, desde, hasta| {
                let Nivel { de, a, gran, .. } = n;
                // REPLACE y no suma: si una versión anterior dejó algo en estos cubos, los
                // minutos mandan.
                tx.execute(
                    &format!(
                        "INSERT OR REPLACE INTO {a} (ts, {dim}, rx, tx)
                         SELECT (ts / {gran}) * {gran} AS cubo, {dim}, SUM(rx), SUM(tx)
                           FROM {de} WHERE ts >= ?1 AND ts < ?2 GROUP BY cubo, {dim}"
                    ),
                    params![desde, hasta],
                )?;
                Ok(())
            })?;
        }
    }
    for n in REMOTE_CAPAS.niveles() {
        agregar(conn, &n, now, |tx, desde, hasta| {
            agregar_hosts(tx, &n, desde, hasta)
        })?;
    }
    for capas in [&IFACE_FAMILY.capas, &APP_FAMILY.capas, &REMOTE_CAPAS] {
        podar(conn, capas, now)?;
    }
    Ok(())
}

/// Agrega los cubos que hayan terminado desde la última vez y mueve la marca, todo o nada.
fn agregar(
    conn: &Connection,
    nivel: &Nivel,
    now: i64,
    copiar: impl Fn(&Transaction, i64, i64) -> rusqlite::Result<()>,
) -> rusqlite::Result<()> {
    let hasta = piso(now, nivel.gran);
    let desde = meta_get(conn, nivel.marca)?.unwrap_or(0);
    if hasta <= desde {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    copiar(&tx, desde, hasta)?;
    meta_set(&tx, nivel.marca, hasta)?;
    tx.commit()
}

/// Como el resto, pero volviendo a aplicar el tope de hosts por app en cada cubo.
fn agregar_hosts(tx: &Transaction, n: &Nivel, desde: i64, hasta: i64) -> rusqlite::Result<()> {
    let Nivel { de, a, gran, .. } = n;
    // Salen por orden de `ts`, que es como están guardadas: basta con ir sumando.
    let mut stmt = tx.prepare(&format!(
        "SELECT ts, app, remote, rx, tx FROM {de} WHERE ts >= ?1 AND ts < ?2 ORDER BY ts"
    ))?;
    let mut filas = stmt.query(params![desde, hasta])?;
    let mut acc: HashMap<(String, String), (u64, u64)> = HashMap::new();
    let mut actual = None;
    while let Some(r) = filas.next()? {
        let cubo = piso(r.get(0)?, *gran);
        if let Some(anterior) = actual.replace(cubo).filter(|c| *c != cubo) {
            poner_hosts(tx, a, anterior, std::mem::take(&mut acc))?;
        }
        let e = acc.entry((r.get(1)?, r.get(2)?)).or_default();
        e.0 += r.get::<_, u64>(3)?;
        e.1 += r.get::<_, u64>(4)?;
    }
    match actual {
        Some(ultimo) => poner_hosts(tx, a, ultimo, acc),
        None => Ok(()),
    }
}

/// Poda por retención. La tabla de días no se poda jamás (histórico indefinido).
///
/// Nunca borra algo que no esté ya en la capa siguiente, y deja siempre entera la última hora
/// (o el último día) que toca. Así, de la marca en adelante no falta nada, aunque esta hora
/// resulte estar adelantada y al corregirla se siga registrando en ese mismo día.
fn podar(conn: &Connection, capas: &Capas, now: i64) -> rusqlite::Result<()> {
    let marcas = leer_marcas(conn, capas)?;
    let sobran_minutos = capas.sobran_minutos(now).min(marcas.hora);
    let sobran_horas = capas.sobran_horas(now).min(marcas.dia);
    for (tabla, sobran, gran, marca, antes) in [
        (
            capas.minuto,
            sobran_minutos,
            HORA,
            capas.poda_minuto,
            marcas.sin_minutos,
        ),
        (
            capas.hora,
            sobran_horas,
            DIA,
            capas.poda_hora,
            marcas.sin_horas,
        ),
    ] {
        let borde = |orden, hasta: i64| -> rusqlite::Result<Option<i64>> {
            conn.query_row(
                &format!("SELECT ts FROM {tabla} WHERE ts < ?1 ORDER BY ts {orden} LIMIT 1"),
                [hasta],
                |r| r.get(0),
            )
            .optional()
        };
        let Some(ultimo) = borde("DESC", sobran)? else {
            continue;
        };
        let hasta = piso(ultimo, gran);
        if borde("ASC", hasta)?.is_none() || !hora_creible(conn, now)? {
            continue;
        }
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        tx.execute(&format!("DELETE FROM {tabla} WHERE ts < ?1"), [hasta])?;
        meta_set(&tx, marca, hasta.max(antes))?;
        tx.commit()?;
    }
    Ok(())
}

/// ¿Se puede borrar fiándose de esta hora? Si el reloj saltó al futuro (una pila agotada, un
/// año mal puesto), todo el detalle parecería viejo. Con esa hora no habrá apenas nada
/// registrado; con la buena, sí.
fn hora_creible(conn: &Connection, now: i64) -> rusqlite::Result<bool> {
    let minutos: i64 = conn.query_row(
        "SELECT COUNT(*) FROM
           (SELECT DISTINCT ts FROM minute_iface WHERE ts > ?1 AND ts <= ?2 LIMIT ?3)",
        params![now - VENTANA_CREIBLE, now, MINUTOS_CREIBLES],
        |r| r.get(0),
    )?;
    Ok(minutos >= MINUTOS_CREIBLES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage;
    use std::path::Path;

    fn mem() -> rusqlite::Connection {
        storage::open(Path::new(":memory:")).unwrap()
    }

    fn suma(conn: &Connection, tabla: &str, donde: &str) -> (i64, i64) {
        conn.query_row(
            &format!("SELECT TOTAL(rx), TOTAL(tx) FROM {tabla} WHERE {donde}"),
            [],
            |r| Ok((r.get::<_, f64>(0)? as i64, r.get::<_, f64>(1)? as i64)),
        )
        .unwrap()
    }

    #[test]
    fn rollup_app_remote_agrega_y_reaplica_top_n() {
        let conn = mem();
        conn.execute_batch(
            "INSERT INTO minute_app_remote VALUES (60,'ff','github.com',100,10);
             INSERT INTO minute_app_remote VALUES (120,'ff','github.com',50,5);
             INSERT INTO minute_app_remote VALUES (60,'ff','fastly.net',1,0);",
        )
        .unwrap();
        maintain(&conn, 3700).unwrap(); // hora 0 completa
        let (rx, tx): (i64, i64) = conn
            .query_row(
                "SELECT rx, tx FROM hour_app_remote WHERE ts=0 AND app='ff' AND remote='github.com'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((rx, tx), (150, 15));
    }

    /// Inserta en `minute_app_remote` una fila `"(otros)"` preexistente + más de
    /// storage::HOSTS_POR_APP hosts reales para la misma app, dentro del mismo cubo de hora.
    fn siembra_minuto_con_otros(conn: &rusqlite::Connection) {
        let mut sql =
            String::from("INSERT INTO minute_app_remote VALUES (60,'ff','(otros)',9999,999);");
        for i in 0..(storage::HOSTS_POR_APP as u64 + 10) {
            sql.push_str(&format!(
                "INSERT INTO minute_app_remote VALUES (60,'ff','h{i}.com',{},0);",
                100 + i
            ));
        }
        conn.execute_batch(&sql).unwrap();
    }

    /// REGRESIÓN del crash-loop (2026-06-16), nivel HORA: el rollup lee minutos
    /// que YA contienen una fila `"(otros)"` y reaplica top-N. Sin idempotencia
    /// generaba DOS filas `"(otros)"` por `(ts, app)` → `UNIQUE constraint failed:
    /// hour_app_remote...` → el daemon moría. Debe rolar sin error y dejar UNA.
    #[test]
    fn rollup_app_remote_horas_no_peta_con_otros_preexistente() {
        let conn = mem();
        siembra_minuto_con_otros(&conn);
        maintain(&conn, 3700).unwrap(); // antes: Err(UNIQUE constraint failed)
        let n_otros: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM hour_app_remote WHERE ts=0 AND app='ff' AND remote='(otros)'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n_otros, 1, "exactamente una fila (otros) en la hora");
        let total: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM hour_app_remote WHERE ts=0 AND app='ff'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            total as usize,
            storage::HOSTS_POR_APP + 1,
            "top-N reales + 1 (otros)"
        );
    }

    /// REGRESIÓN del crash-loop, nivel DÍA y end-to-end: tras limpiar las horas en
    /// el portátil, el choque se MUDÓ a `day_app_remote` (confirmado 2026-06-16).
    /// `maintain` debe rolar minuto→hora→día completo sin violar la PK en NINGÚN
    /// nivel, dejando una sola `"(otros)"` en cada tabla.
    #[test]
    fn maintain_no_peta_con_otros_en_app_remote_hasta_dias() {
        let conn = mem();
        siembra_minuto_con_otros(&conn);
        maintain(&conn, 2 * 86_400).unwrap(); // dos días después: rola todo el camino
        for tbl in ["hour_app_remote", "day_app_remote"] {
            let n_otros: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {tbl} WHERE app='ff' AND remote='(otros)'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n_otros, 1, "{tbl}: exactamente una fila (otros)");
        }
    }

    #[test]
    fn agrega_minutos_a_horas_completas() {
        let conn = mem();
        // Dos minutos de la hora 0 y uno de la hora en curso (no debe rolarse).
        conn.execute_batch(
            "INSERT INTO minute_iface VALUES (60, 'eth0', 100, 10);
             INSERT INTO minute_iface VALUES (120, 'eth0', 50, 5);
             INSERT INTO minute_iface VALUES (3660, 'eth0', 999, 99);",
        )
        .unwrap();
        maintain(&conn, 3_700).unwrap(); // hora en curso = [3600, 7200)
        let (rx, tx): (i64, i64) = conn
            .query_row(
                "SELECT rx, tx FROM hour_iface WHERE ts=0 AND iface='eth0'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((rx, tx), (150, 15));
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM hour_iface", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn cada_hora_se_agrega_una_vez_y_la_marca_no_retrocede() {
        let conn = mem();
        conn.execute_batch(
            "INSERT INTO minute_iface VALUES (60, 'eth0', 100, 10);
             INSERT INTO minute_app_remote VALUES (60, 'ff', 'a.com', 100, 10);
             INSERT INTO minute_iface VALUES (18060, 'eth0', 7, 1);
             INSERT INTO minute_app_remote VALUES (18060, 'ff', 'a.com', 7, 1);",
        )
        .unwrap();
        maintain(&conn, 6 * 3_600 + 5).unwrap(); // el reloj va cuatro horas adelantado
        assert_eq!(meta_get(&conn, "hour_watermark").unwrap(), Some(6 * 3_600));
        // Se corrige la hora, y los minutos de la hora 0 ya se podaron: nada se rehace con lo
        // que quede.
        conn.execute_batch(
            "DELETE FROM minute_iface WHERE ts = 60; DELETE FROM minute_app_remote WHERE ts = 60;",
        )
        .unwrap();
        for now in [2 * 3_600 + 5, 3 * 3_600 + 5, 6 * 3_600 + 50] {
            maintain(&conn, now).unwrap();
            for marca in ["hour_watermark", "hour_watermark_app_remote"] {
                assert_eq!(meta_get(&conn, marca).unwrap(), Some(6 * 3_600));
            }
            assert_eq!(suma(&conn, "hour_iface", "1"), (107, 11));
            assert_eq!(suma(&conn, "hour_app_remote", "1"), (107, 11));
        }
    }

    #[test]
    fn lo_que_dejo_una_version_anterior_en_el_futuro_no_se_suma_dos_veces() {
        // Hasta la 0.8.4 las marcas retrocedían con el reloj: puede haber horas ya
        // agregadas más allá de la marca.
        let conn = mem();
        conn.execute_batch(
            "INSERT INTO minute_iface VALUES (3660, 'eth0', 5, 1);
             INSERT INTO hour_iface VALUES (3600, 'eth0', 5, 1);
             INSERT INTO minute_app_remote VALUES (3660, 'ff', 'a.com', 5, 1);
             INSERT INTO hour_app_remote VALUES (3600, 'ff', 'a.com', 5, 1);",
        )
        .unwrap();
        maintain(&conn, 7_205).unwrap();
        assert_eq!(suma(&conn, "hour_iface", "1"), (5, 1));
        assert_eq!(suma(&conn, "hour_app_remote", "1"), (5, 1));
    }

    #[test]
    fn si_algo_falla_a_mitad_no_queda_a_medias() {
        let conn = mem();
        conn.execute_batch(
            "INSERT INTO minute_iface VALUES (60, 'eth0', 100, 10);
             CREATE TRIGGER falla BEFORE INSERT ON meta BEGIN SELECT RAISE(ABORT, 'x'); END;",
        )
        .unwrap();
        assert!(maintain(&conn, 7_205).is_err());
        assert_eq!(
            suma(&conn, "hour_iface", "1"),
            (0, 0),
            "ni la hora ni la marca"
        );
        conn.execute_batch("DROP TRIGGER falla;").unwrap();
        maintain(&conn, 7_205).unwrap();
        assert_eq!(suma(&conn, "hour_iface", "1"), (100, 10));
    }

    /// Lo que hace falta registrar justo antes de `now` para fiarse de esa hora.
    fn registrar_lo_creible(conn: &Connection, now: i64) {
        for i in 1..=MINUTOS_CREIBLES {
            conn.execute(
                "INSERT INTO minute_iface VALUES (?1, 'eth0', 1, 0)",
                [piso(now, 60) - i * 60],
            )
            .unwrap();
        }
    }

    #[test]
    fn un_salto_del_reloj_al_futuro_no_borra_el_historico() {
        let conn = mem();
        let hoy = 1_000 * DIA + 10 * 3_600;
        registrar_lo_creible(&conn, hoy);
        maintain(&conn, hoy).unwrap();
        let futuro = hoy + 3_000 * DIA; // alguien puso mal el año
        maintain(&conn, futuro).unwrap();
        assert_eq!(suma(&conn, "minute_iface", "1").0, MINUTOS_CREIBLES);
        // De vuelta a la hora buena, todo sigue ahí.
        maintain(&conn, hoy + 600).unwrap();
        assert_eq!(suma(&conn, "minute_iface", "1").0, MINUTOS_CREIBLES);
        // Si de verdad se usa el equipo en esa otra fecha, se da por buena.
        registrar_lo_creible(&conn, futuro);
        maintain(&conn, futuro).unwrap();
        let ultima_hora = 60; // la última que toca la poda se queda entera
        assert_eq!(
            suma(&conn, "minute_iface", "1").0,
            MINUTOS_CREIBLES + ultima_hora
        );
        assert_eq!(suma(&conn, "day_iface", "1").0, MINUTOS_CREIBLES);
    }

    #[test]
    fn lo_podado_con_el_reloj_adelantado_se_sigue_viendo_por_horas() {
        use crate::consulta::Foto;
        let conn = mem();
        let hoy = 1_000 * DIA + 10 * HORA + 1_800;
        let hosts = |ts: i64, n: i64| {
            conn.execute(
                "INSERT INTO minute_app_remote VALUES (?1, 'ff', 'a.com', ?2, 0)",
                [ts, n],
            )
            .unwrap();
        };
        registrar_lo_creible(&conn, hoy);
        hosts(hoy - 2 * HORA, 100);
        hosts(hoy - 300, 10);
        maintain(&conn, hoy).unwrap();
        // Ocho días adelantado: los minutos de hosts (7 días) parecen viejos y se borran.
        maintain(&conn, hoy + 8 * DIA).unwrap();
        assert_eq!(
            suma(&conn, "minute_app_remote", "1").0,
            10,
            "queda la última hora"
        );
        // Se corrige la hora, y se sigue midiendo.
        hosts(hoy + HORA, 1);
        let visto = |a, b| -> u64 {
            let filas = Foto::sola(&conn)
                .hosts(a, b, None, hoy + HORA + 60)
                .unwrap();
            filas.iter().map(|f| f.rx).sum()
        };
        assert_eq!(visto(hoy - DIA, hoy + HORA + 60), 111);
        assert_eq!(visto(hoy + HORA, hoy + HORA + 60), 1, "lo nuevo, al minuto");
    }

    #[test]
    fn dos_saltos_de_reloj_no_esconden_las_horas_del_dia() {
        use crate::consulta::Foto;
        // Hosts a las 10:15; el reloj salta 100 días y se usa el equipo seis horas; se
        // corrige, y hay más hosts a las 12:15. Del día se tiene que ver todo.
        let conn = mem();
        let dia = 1_000 * DIA;
        let hosts = |ts: i64, n: i64| {
            let fila = ("ff".to_string(), "a.com".to_string(), n as u64, 0);
            let minuto = crate::pendiente::Minuto {
                ts,
                hosts: vec![fila],
                ..Default::default()
            };
            storage::preparar(&conn, &[std::sync::Arc::new(minuto)], &Default::default())
                .unwrap()
                .commit()
                .unwrap();
        };
        hosts(dia + 9 * HORA, 1_000);
        hosts(dia + 10 * HORA + 900, 100);
        maintain(&conn, dia + 10 * HORA + 960).unwrap();
        let futuro = dia + 100 * DIA + 17 * HORA;
        registrar_lo_creible(&conn, futuro);
        maintain(&conn, futuro).unwrap();
        maintain(&conn, futuro + 60).unwrap();
        hosts(dia + 10 * HORA + 1_800, 10);
        hosts(dia + 12 * HORA + 900, 1);
        let ahora = dia + 13 * HORA;
        maintain(&conn, ahora).unwrap();
        let visto = |a, b| -> u64 {
            let filas = Foto::sola(&conn).hosts(a, b, None, ahora).unwrap();
            filas.iter().map(|f| f.rx).sum()
        };
        assert_eq!(visto(dia, ahora), 1_111);
        assert_eq!(visto(dia + 9 * HORA, dia + 10 * HORA), 1_000, "por horas");
        assert_eq!(visto(dia + 10 * HORA, dia + 11 * HORA), 110);
        assert_eq!(
            visto(dia + 10 * HORA + 1_800, ahora),
            11,
            "al minuto desde entonces"
        );
        assert_eq!(visto(0, i64::MAX), 1_111);
    }

    #[test]
    fn la_marca_de_poda_tampoco_retrocede() {
        let conn = mem();
        let hoy = 1_000 * DIA + 10 * HORA;
        let poner = |ts: i64| {
            conn.execute(
                "INSERT INTO minute_app_remote VALUES (?1,'ff','a',1,0)",
                [ts],
            )
            .unwrap()
        };
        poner(hoy - 5 * HORA);
        poner(hoy);
        let futuro = hoy + 10 * DIA;
        registrar_lo_creible(&conn, futuro);
        maintain(&conn, futuro).unwrap();
        let marca = meta_get(&conn, "minute_pruned_app_remote").unwrap();
        assert_eq!(marca, Some(hoy));
        conn.execute("DELETE FROM minute_app_remote", []).unwrap(); // y después, todo lo demás
                                                                    // El reloj vuelve a la mañana, y hay tráfico; y otra vez al futuro.
        poner(hoy - 7 * HORA);
        poner(hoy - 6 * HORA);
        maintain(&conn, futuro + 60).unwrap();
        let marca = meta_get(&conn, "minute_pruned_app_remote").unwrap();
        assert_eq!(marca, Some(hoy), "lo borrado sigue borrado");
    }

    #[test]
    fn nunca_se_poda_lo_que_no_esta_en_la_capa_siguiente() {
        let conn = mem();
        let now = 1_000 * DIA;
        registrar_lo_creible(&conn, now);
        conn.execute_batch(
            "INSERT INTO minute_iface VALUES (60, 'viejo', 5, 5);
             INSERT INTO minute_iface VALUES (7260, 'ultimo', 1, 1);
             INSERT INTO hour_iface VALUES (86400, 'viejo', 7, 7);
             INSERT INTO hour_iface VALUES (259200, 'ultimo', 1, 1);",
        )
        .unwrap();
        podar(&conn, &IFACE_FAMILY.capas, now).unwrap(); // sin agregar antes
        assert_eq!(suma(&conn, "minute_iface", "iface = 'viejo'"), (5, 5));
        assert_eq!(suma(&conn, "hour_iface", "iface = 'viejo'"), (7, 7));
        maintain(&conn, now).unwrap();
        assert_eq!(suma(&conn, "minute_iface", "iface = 'viejo'"), (0, 0));
        assert_eq!(suma(&conn, "hour_iface", "iface = 'viejo'"), (0, 0));
        assert_eq!(suma(&conn, "day_iface", "iface = 'viejo'"), (12, 12));
        // La última hora y el último día que tocaba la poda se quedan enteros.
        assert_eq!(suma(&conn, "minute_iface", "iface = 'ultimo'"), (1, 1));
        assert_eq!(suma(&conn, "hour_iface", "iface = 'ultimo'"), (1, 1));
        assert_eq!(meta_get(&conn, "minute_pruned").unwrap(), Some(7_200));
        assert_eq!(meta_get(&conn, "hour_pruned").unwrap(), Some(259_200));
    }

    #[test]
    fn agrega_horas_a_dias_utc() {
        let conn = mem();
        conn.execute_batch(
            "INSERT INTO hour_iface VALUES (0, 'eth0', 10, 1);
             INSERT INTO hour_iface VALUES (3600, 'eth0', 20, 2);",
        )
        .unwrap();
        maintain(&conn, 90_000).unwrap(); // día en curso = [86400, 172800)
        let (rx, tx): (i64, i64) = conn
            .query_row("SELECT rx, tx FROM day_iface WHERE ts=0", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((rx, tx), (30, 3));
    }

    #[test]
    fn la_poda_respeta_la_retencion_de_cada_capa() {
        let conn = mem();
        let now = 1_000 * DIA;
        registrar_lo_creible(&conn, now);
        for dias in [1, 6, 8, 9, 89, 91, 92, 729, 731, 732] {
            conn.execute_batch(&format!(
                "INSERT INTO minute_iface VALUES ({ts}, 'e', 1, 1);
                 INSERT INTO minute_app_remote VALUES ({ts}, 'a', 'h', 1, 1);",
                ts = now - dias * DIA
            ))
            .unwrap();
        }
        maintain(&conn, now).unwrap();
        let quedan = |tabla| suma(&conn, tabla, "tx > 0").1;
        // Lo que no pasa de la retención, y el primero que pasa (91, 731, 8 y 91 días).
        assert_eq!(quedan("minute_iface"), 6, "90 días");
        assert_eq!(quedan("hour_iface"), 9, "2 años");
        assert_eq!(quedan("day_iface"), 10, "para siempre");
        assert_eq!(quedan("minute_app_remote"), 3, "7 días");
        assert_eq!(quedan("hour_app_remote"), 6, "90 días");
        assert_eq!(quedan("day_app_remote"), 10, "para siempre");
    }

    #[test]
    fn maintain_rola_tambien_la_familia_app() {
        let conn = mem();
        conn.execute_batch(
            "INSERT INTO minute_iface VALUES (60, 'eth0', 100, 10);
             INSERT INTO minute_app VALUES (60, 'firefox', 40, 4);
             INSERT INTO minute_app VALUES (120, 'firefox', 60, 6);",
        )
        .unwrap();
        maintain(&conn, 2 * 86_400).unwrap(); // dos días después: todo rolado
        let (rx, tx): (i64, i64) = conn
            .query_row(
                "SELECT rx, tx FROM day_app WHERE ts=0 AND app='firefox'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((rx, tx), (100, 10));
        // y la familia iface sigue funcionando
        let (rx, _): (i64, i64) = conn
            .query_row("SELECT rx, tx FROM day_iface WHERE ts=0", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(rx, 100);
    }

    #[test]
    fn watermarks_de_familias_son_independientes() {
        let conn = mem();
        maintain(&conn, 7_200).unwrap();
        assert_eq!(meta_get(&conn, "hour_watermark").unwrap(), Some(7_200));
        assert_eq!(meta_get(&conn, "hour_watermark_app").unwrap(), Some(7_200));
    }

    #[test]
    fn maintain_cubre_apagon_multidia() {
        let conn = mem();
        // Minutos de dos días distintos (día 1 y día 2), daemon "apagado" desde entonces.
        conn.execute_batch(
            "INSERT INTO minute_iface VALUES (86460, 'eth0', 100, 10);
             INSERT INTO minute_iface VALUES (90060, 'eth0', 50, 5);
             INSERT INTO minute_iface VALUES (172860, 'eth0', 200, 20);",
        )
        .unwrap();
        // Arranque en el día 5: una sola llamada debe dejar day_iface completo.
        maintain(&conn, 5 * 86_400 + 100).unwrap();
        let d1: (i64, i64) = conn
            .query_row("SELECT rx, tx FROM day_iface WHERE ts=86400", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        let d2: (i64, i64) = conn
            .query_row("SELECT rx, tx FROM day_iface WHERE ts=172800", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(d1, (150, 15));
        assert_eq!(d2, (200, 20));
    }
}
