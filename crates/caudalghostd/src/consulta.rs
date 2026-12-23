//! Consultas del histórico. Todas salen de una `Foto`: lo guardado en la base y lo que aún no
//! lo está, vistos en un mismo instante. Así el minuto en curso ya cuenta, y si la base falla
//! un rato no aparece un hueco.

use crate::pendiente::{candado, Minuto, Pendiente};
use crate::storage::{self, leer_marcas, Family, APP_FAMILY, IFACE_FAMILY, OTROS, REMOTE_CAPAS};
use crate::tramos::{self, piso, Capas, Marcas, Tramo, HORA};
use caudalghost_core::iface::Clases;
use caudalghost_core::proto::{AppRow, Bucket, RemoteRow, SeriePoint, TotalRow};
use rusqlite::{named_params, Connection};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Tope de hosts de una respuesta: acota su tamaño. Lo que no cabe se suma en «(otros)».
const TOPE_HOSTS: usize = 500;
/// Hosts distintos que se manejan a la vez para elegir esos: acota la memoria. Al pasarse, la
/// mitad con menos tráfico va a «(otros)».
const TOPE_EN_MEMORIA: usize = 200_000;

/// Abre la base, toma una foto y la usa para responder. Cada consulta tiene su conexión, de
/// solo lectura: ni espera a quien escribe ni le estorba. Si la base resulta estar dañada,
/// queda denunciada para que el daemon la cambie.
pub fn con_foto<T>(
    ruta: &Path,
    pendiente: &Mutex<Pendiente>,
    f: impl FnOnce(&Foto) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut generacion = 0;
    let responder = || {
        // Todo esto, con el candado tomado: ni se guarda un minuto entre que se mira la base
        // y se copia lo pendiente (faltaría o saldría dos veces), ni se cambia de base
        // mientras se abre.
        let p = candado(pendiente);
        generacion = p.generacion();
        let conn = storage::abrir_lectura(ruta)?;
        conn.execute_batch("BEGIN")?;
        // SQLite no fija lo que ve con el BEGIN, sino con la primera lectura.
        conn.query_row("SELECT COUNT(*) FROM meta", [], |r| r.get::<_, i64>(0))?;
        let sin_guardar = p.copiar();
        drop(p);
        f(&Foto {
            conn: &conn,
            sin_guardar,
        })
    };
    let r = responder();
    if let Err(e) = &r {
        if storage::es_corrupcion(e) {
            candado(pendiente).denunciar(generacion, format!("{e:#}"));
        }
    }
    r
}

/// Ver la descripción del módulo.
pub struct Foto<'a> {
    conn: &'a Connection,
    /// Minutos que en ese instante no estaban en la base.
    sin_guardar: Vec<Arc<Minuto>>,
}

impl<'a> Foto<'a> {
    /// Una base en la que ya está todo guardado.
    pub fn sola(conn: &'a Connection) -> Self {
        Self {
            conn,
            sin_guardar: Vec::new(),
        }
    }

    /// Totales por interfaz en `[start, end)`. Para el total de red no hay que sumarlas
    /// todas: ver `caudalghost_core::iface`.
    pub fn total(&self, start: i64, end: i64, now: i64) -> rusqlite::Result<Vec<TotalRow>> {
        let filas = self.por_nombre(&IFACE_FAMILY, start, end, now)?;
        Ok(filas
            .into_iter()
            .map(|(iface, (rx, tx))| TotalRow { iface, rx, tx })
            .collect())
    }

    /// Totales por aplicación en `[start, end)`.
    pub fn apps(&self, start: i64, end: i64, now: i64) -> rusqlite::Result<Vec<AppRow>> {
        let filas = self.por_nombre(&APP_FAMILY, start, end, now)?;
        Ok(filas
            .into_iter()
            .map(|(app, (rx, tx))| AppRow { app, rx, tx })
            .collect())
    }

    /// Hosts con más tráfico en `[start, end)`, de mayor a menor; de una app o de todas.
    pub fn hosts(
        &self,
        start: i64,
        end: i64,
        app: Option<&str>,
        now: i64,
    ) -> rusqlite::Result<Vec<RemoteRow>> {
        let marcas = leer_marcas(self.conn, &REMOTE_CAPAS)?;
        let tramos = REMOTE_CAPAS.repartir(start, end, now, marcas);
        if tramos.is_empty() {
            return Ok(Vec::new());
        }
        // `:app` va ligado (puede contener comillas) y solo aparece en el SQL si hay filtro.
        let filtro = if app.is_some() { "AND app = :app" } else { "" };
        let mut stmt = self
            .conn
            .prepare(&tramos::sql("remote, rx, tx", &tramos, filtro))?;
        let filas = match app {
            Some(a) => stmt.query(named_params! { ":app": a })?,
            None => stmt.query([])?,
        };
        let mut acc = sumar_filas(filas, TOPE_EN_MEMORIA)?;
        // Lo pendiente se suma ANTES de recortar: un host nuevo puede ser de los primeros.
        for m in self.minutos(&tramos) {
            for (a, host, rx, tx) in &m.hosts {
                if app.is_none_or(|x| x == a) {
                    sumar(acc.entry(host.clone()).or_default(), (*rx, *tx));
                }
            }
        }
        let mut otros = acc.remove(OTROS).unwrap_or_default();
        let mut filas: Vec<(String, (u64, u64))> = acc.into_iter().collect();
        let de_mayor_a_menor = |f: &(String, (u64, u64))| Reverse(f.1 .0 + f.1 .1);
        filas.sort_by_key(de_mayor_a_menor);
        for (_, s) in filas.drain(TOPE_HOSTS.min(filas.len())..) {
            sumar(&mut otros, s);
        }
        if otros != (0, 0) {
            filas.push((OTROS.to_string(), otros));
            filas.sort_by_key(de_mayor_a_menor);
        }
        Ok(filas
            .into_iter()
            .map(|(host, (rx, tx))| RemoteRow { host, rx, tx })
            .collect())
    }

    /// Serie temporal del caudal de red en `[start, end)`, por cubos de `bucket`.
    ///
    /// Suma solo las interfaces que cuentan en el total (`caudalghost_core::iface`) y usa los
    /// mismos tramos que `total`: para un mismo rango, la suma de la serie es el total. Pedir
    /// un cubo más fino que lo que se conserva (minutos de hace un año) es un error: esa
    /// granularidad ya no existe, y nunca se interpola.
    ///
    /// Los cubos se alinean a UTC; el cliente pliega los días a su hora local
    /// (`caudalghost_core::serie`).
    pub fn serie(
        &self,
        start: i64,
        end: i64,
        bucket: Bucket,
        clases: &Clases,
        now: i64,
    ) -> anyhow::Result<Vec<SeriePoint>> {
        let marcas = leer_marcas(self.conn, &IFACE_FAMILY.capas)?;
        let tramos = IFACE_FAMILY.capas.repartir(start, end, now, marcas);
        let Some(gran) = tramos.iter().map(|t| t.gran).max() else {
            return Ok(Vec::new());
        };
        let b = bucket.secs();
        if b < gran {
            anyhow::bail!(
                "granularidad de {b}s no disponible para ese rango (la fuente es de {gran}s)"
            );
        }
        let vistas = self.ifaces(start, end, now, marcas)?;
        let suman = clases.cuentan(vistas.iter().map(String::as_str));
        if suman.is_empty() {
            return Ok(Vec::new());
        }
        // Se filtra aquí y no después: un servidor con contenedores puede tener cientos de
        // interfaces, y solo cuentan una o dos.
        let huecos = vec!["?"; suman.len()].join("), (");
        let mut stmt = self.conn.prepare(&format!(
            "WITH suman(iface) AS (VALUES ({huecos})) {}",
            tramos::sql(
                "ts, rx, tx",
                &tramos,
                "AND iface IN (SELECT iface FROM suman)"
            )
        ))?;
        let mut cubos: BTreeMap<i64, (u64, u64)> = BTreeMap::new();
        let mut filas = stmt.query(rusqlite::params_from_iter(&suman))?;
        while let Some(r) = filas.next()? {
            let cubo = piso(r.get(0)?, b);
            sumar(cubos.entry(cubo).or_default(), (r.get(1)?, r.get(2)?));
        }
        for m in self.minutos(&tramos) {
            for (iface, rx, tx) in &m.ifaces {
                if suman.contains(iface) {
                    sumar(cubos.entry(piso(m.ts, b)).or_default(), (*rx, *tx));
                }
            }
        }
        Ok(cubos
            .into_iter()
            .map(|(ts, (rx, tx))| SeriePoint { ts, rx, tx })
            .collect())
    }

    /// Suma por nombre (interfaz o app) en `[start, end)`.
    ///
    /// Exacto mientras haya minutos (~90 días). Más atrás, los bordes caen en la hora o en el
    /// día UTC más cercano, que es lo más fino que se conserva (ver `tramos`).
    fn por_nombre(
        &self,
        fam: &Family,
        start: i64,
        end: i64,
        now: i64,
    ) -> rusqlite::Result<BTreeMap<String, (u64, u64)>> {
        let marcas = leer_marcas(self.conn, &fam.capas)?;
        let tramos = fam.capas.repartir(start, end, now, marcas);
        if tramos.is_empty() {
            return Ok(BTreeMap::new());
        }
        let dim = fam.dim;
        let mut stmt = self
            .conn
            .prepare(&tramos::sql(&format!("{dim}, rx, tx"), &tramos, ""))?;
        let mut acc = sumar_filas(stmt.query([])?, usize::MAX)?;
        for m in self.minutos(&tramos) {
            for (nombre, rx, tx) in (fam.filas)(m) {
                sumar(acc.entry(nombre.clone()).or_default(), (*rx, *tx));
            }
        }
        Ok(acc.into_iter().collect())
    }

    /// Nombres de las interfaces con datos en `[start, end)` (o en esas horas). Salen de la
    /// capa de horas: recorrer los minutos de un mes para sacar unos nombres tarda más que la
    /// propia consulta.
    fn ifaces(
        &self,
        start: i64,
        end: i64,
        now: i64,
        marcas: Marcas,
    ) -> rusqlite::Result<Vec<String>> {
        let sin_minutos = Capas {
            ret_minuto: 0,
            ..IFACE_FAMILY.capas
        };
        let hasta = piso(end.saturating_add(HORA - 1), HORA);
        let tramos = sin_minutos.repartir(piso(start, HORA), hasta, now, marcas);
        let mut v: Vec<String> = Vec::new();
        if !tramos.is_empty() {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT DISTINCT iface FROM ({})",
                tramos::sql("iface", &tramos, "")
            ))?;
            v = stmt
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
        }
        for m in self.minutos(&tramos) {
            v.extend(m.ifaces.iter().map(|f| f.0.clone()));
        }
        Ok(v)
    }

    /// Minutos sin guardar que caen en lo que cubren unos tramos.
    fn minutos<'s>(&'s self, tramos: &[Tramo]) -> impl Iterator<Item = &'s Arc<Minuto>> {
        let desde = tramos.first().map_or(i64::MAX, |t| t.desde);
        let hasta = tramos.last().map_or(i64::MIN, |t| t.hasta);
        self.sin_guardar
            .iter()
            .filter(move |m| m.ts >= desde && m.ts < hasta)
    }
}

fn sumar(acc: &mut (u64, u64), (rx, tx): (u64, u64)) {
    acc.0 += rx;
    acc.1 += tx;
}

/// Suma filas `(nombre, rx, tx)` por nombre, según llegan. Con un `GROUP BY`, SQLite las
/// ordenaría antes (un mes de un servidor son millones), en un archivo temporal. Si hay más
/// de `tope` nombres distintos, los de menos tráfico se juntan en «(otros)».
fn sumar_filas(
    mut filas: rusqlite::Rows,
    tope: usize,
) -> rusqlite::Result<HashMap<String, (u64, u64)>> {
    let mut acc: HashMap<String, (u64, u64)> = HashMap::new();
    while let Some(r) = filas.next()? {
        let nombre = r.get_ref(0)?.as_str()?;
        let suma = (r.get(1)?, r.get(2)?);
        // Los nombres se repiten mucho: solo se copia el que aún no estaba.
        match acc.get_mut(nombre) {
            Some(e) => sumar(e, suma),
            None => {
                if acc.len() >= tope {
                    juntar_los_menores(&mut acc);
                }
                // Puede ser «(otros)», y acabar de crearse.
                sumar(acc.entry(nombre.to_string()).or_default(), suma);
            }
        }
    }
    Ok(acc)
}

/// Pasa a «(otros)» la mitad con menos tráfico.
fn juntar_los_menores(acc: &mut HashMap<String, (u64, u64)>) {
    let mut otros = acc.remove(OTROS).unwrap_or_default();
    let mut sumas: Vec<u64> = acc.values().map(|(rx, tx)| rx + tx).collect();
    let mitad = sumas.len() / 2;
    let corte = *sumas.select_nth_unstable(mitad).1;
    // Puede haber muchos empatados justo en el corte: de esos, solo los que falten hasta
    // completar la mitad.
    let mayores = sumas.iter().filter(|s| **s > corte).count();
    let mut empatados = mitad.saturating_sub(mayores);
    acc.retain(|_, s| {
        let suma = s.0 + s.1;
        let queda = suma > corte || (suma == corte && empatados > 0);
        if suma == corte {
            empatados = empatados.saturating_sub(1);
        }
        if !queda {
            sumar(&mut otros, *s);
        }
        queda
    });
    acc.insert(OTROS.to_string(), otros);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{self, guardar_marcas_de_prueba, preparar};
    use crate::tramos::DIA;
    use caudalghost_core::retention::MINUTE_RETENTION_SECS;
    use caudalghost_core::types::{AppDelta, AppRemoteDelta, IfaceDelta};
    use rusqlite::params;
    use std::path::Path;

    fn mem() -> Connection {
        storage::open(Path::new(":memory:")).unwrap()
    }

    // Consultas sobre una base al día y sin nada pendiente.
    fn query_total(conn: &Connection, a: i64, b: i64, now: i64) -> rusqlite::Result<Vec<TotalRow>> {
        guardar_marcas_de_prueba(conn, now);
        Foto::sola(conn).total(a, b, now)
    }
    fn query_total_apps(
        conn: &Connection,
        a: i64,
        b: i64,
        now: i64,
    ) -> rusqlite::Result<Vec<AppRow>> {
        guardar_marcas_de_prueba(conn, now);
        Foto::sola(conn).apps(a, b, now)
    }
    fn query_top_remotes(
        conn: &Connection,
        a: i64,
        b: i64,
        app: Option<&str>,
        now: i64,
    ) -> rusqlite::Result<Vec<(String, u64, u64)>> {
        guardar_marcas_de_prueba(conn, now);
        let filas = Foto::sola(conn).hosts(a, b, app, now)?;
        Ok(filas.into_iter().map(|f| (f.host, f.rx, f.tx)).collect())
    }
    fn query_series(
        conn: &Connection,
        a: i64,
        b: i64,
        cubo: Bucket,
        now: i64,
    ) -> anyhow::Result<Vec<SeriePoint>> {
        guardar_marcas_de_prueba(conn, now);
        Foto::sola(conn).serie(a, b, cubo, &storage::leer_clases(conn)?, now)
    }

    #[test]
    fn top_remotes_rango_largo_por_app_cruza_capas() {
        // Rango de 30 días: rama 2 (hora ∪ minuto), con :app repetido en ambos
        // sub-SELECT. Verifica que el binding por nombre funciona multi-rama.
        let conn = mem();
        let now = 100 * 86_400 + 1800; // 100º día + media hora
        let start = now - 30 * 86_400;
        // capa hora (dentro de [start, c2)) y capa minuto (hora en curso)
        conn.execute_batch(
            "INSERT INTO hour_app_remote VALUES (7002000,'firefox','github.com',100,10);
             INSERT INTO hour_app_remote VALUES (7002000,'spotify','scdn.co',200,2);
             INSERT INTO minute_app_remote VALUES (8640060,'firefox','fastly.net',7,0);",
        )
        .unwrap();
        let f = query_top_remotes(&conn, start, now, Some("firefox"), now).unwrap();
        // Solo firefox: github (de hora) + fastly (de minuto), sin scdn de spotify.
        assert_eq!(f.len(), 2);
        assert!(f.iter().any(|(h, rx, _)| h == "github.com" && *rx == 100));
        assert!(f.iter().any(|(h, rx, _)| h == "fastly.net" && *rx == 7));
        assert!(f.iter().all(|(h, _, _)| h != "scdn.co"));
    }

    #[test]
    fn lo_que_no_cabe_en_el_top_va_a_otros() {
        let conn = mem();
        let now = 1_000i64;
        let n = TOPE_HOSTS + 100;
        let mut batch =
            String::from("INSERT INTO minute_app_remote VALUES (1000,'ff','(otros)',7,1);");
        for i in 0..n {
            batch.push_str(&format!(
                "INSERT INTO minute_app_remote VALUES (1000,'ff','h{i}.example',{},0);",
                n - i
            ));
        }
        conn.execute_batch(&batch).unwrap();
        let rows = query_top_remotes(&conn, 0, now + 1, None, now).unwrap();
        assert_eq!(rows.len(), TOPE_HOSTS + 1, "el tope y «(otros)»");
        // No se pierde ni un byte: los 100 últimos y lo que ya venía plegado.
        let suma: u64 = rows.iter().map(|r| r.1).sum();
        assert_eq!(suma as usize, n * (n + 1) / 2 + 7);
        let otros: Vec<_> = rows.iter().filter(|r| r.0 == "(otros)").collect();
        assert_eq!(otros, [&("(otros)".to_string(), 100 * 101 / 2 + 7, 1)]);
        assert!(rows.windows(2).all(|p| p[0].1 + p[0].2 >= p[1].1 + p[1].2));
    }

    #[test]
    fn top_remotes_global_no_trunca_hosts_de_multiples_apps() {
        // Regresión R-01: la query global (app=None) agrupa por remote sobre TODAS
        // las apps, así que el nº de remotos distintos puede ser (nº apps × ingest).
        // 6 apps × 40 remotos únicos = 240 distintos < tope → no deben truncarse.
        let conn = mem();
        let now = 1000i64;
        let mut batch = String::new();
        let mut peso = 10_000;
        for app in 0..6 {
            for h in 0..40 {
                peso -= 1;
                batch.push_str(&format!(
                    "INSERT INTO minute_app_remote VALUES ({now},'app{app}','a{app}-h{h}.example',{peso},0);\n"
                ));
            }
        }
        conn.execute_batch(&batch).unwrap();
        let rows = query_top_remotes(&conn, 0, now + 1, None, now).unwrap();
        assert_eq!(
            rows.len(),
            240,
            "240 hosts globales distintos no deben truncarse (tope {TOPE_HOSTS})"
        );
    }

    #[test]
    fn app_remote_insert_y_top_global_y_por_app() {
        let conn = mem();
        conn.execute_batch(
            "INSERT INTO minute_app_remote VALUES (60, 'firefox', 'github.com', 100, 10);
             INSERT INTO minute_app_remote VALUES (60, 'firefox', 'fastly.net', 5, 0);
             INSERT INTO minute_app_remote VALUES (60, 'spotify', 'scdn.co', 200, 2);",
        )
        .unwrap();
        // global en [60,120): scdn.co (200) > github (100) > fastly (5)
        let g = query_top_remotes(&conn, 60, 120, None, 120).unwrap();
        assert_eq!(g[0].0, "scdn.co");
        assert_eq!((g[0].1, g[0].2), (200, 2));
        assert_eq!(g.len(), 3);
        // por-app firefox: github + fastly, sin scdn
        let f = query_top_remotes(&conn, 60, 120, Some("firefox"), 120).unwrap();
        assert_eq!(f.len(), 2);
        assert!(f.iter().all(|(h, _, _)| h != "scdn.co"));
        assert!(f.iter().any(|(h, rx, _)| h == "github.com" && *rx == 100));
    }

    #[test]
    fn query_total_reciente_exacta_cruzando_frontera_de_hora() {
        let conn = mem();
        let now = 200_000_i64; // C2 = 198_000, mitad de hora
        conn.execute_batch(
            "INSERT INTO minute_iface VALUES (196500, 'eth0', 10, 1);
             INSERT INTO minute_iface VALUES (197940, 'eth0', 20, 2);
             INSERT INTO minute_iface VALUES (198060, 'eth0', 30, 3);
             INSERT INTO minute_iface VALUES (196380, 'eth0', 999, 999); -- antes de start
             -- la misma data ya rolada a hour: NO debe double-contarse
             INSERT INTO hour_iface VALUES (194400, 'eth0', 777, 77);",
        )
        .unwrap();
        // ventana tipo '1h' con start no alineado (196_400) cruzando C2
        let rows = query_total(&conn, 196_400, now, now).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].rx, rows[0].tx), (60, 6)); // 10+20+30 exacto, sin duplicar
    }

    #[test]
    fn query_total_inicio_fuera_de_minutos_compone_horas_y_minutos() {
        let conn = mem();
        let now = 86_401_800_i64; // día 1000 a las 00:30 → C1 = C2... no: C2 = 86_400_000, C1 = 86_400_000
        let start = now - 100 * 86_400; // = 77_761_800, fuera de retención de minutos (90d), dentro de horas
        conn.execute_batch(
            "INSERT INTO hour_iface VALUES (77763600, 'eth0', 100, 10);  -- dentro de [start, C2)
             INSERT INTO hour_iface VALUES (77752800, 'eth0', 999, 99);  -- antes de start → fuera (cuantización de cabeza)
             INSERT INTO minute_iface VALUES (86401200, 'eth0', 5, 1);   -- hora en curso
             INSERT INTO day_iface VALUES (86313600, 'eth0', 777, 77);   -- la rama 2 IGNORA day → no debe contarse",
        )
        .unwrap();
        let rows = query_total(&conn, start, now, now).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].rx, rows[0].tx), (105, 11));
    }

    #[test]
    fn query_total_inicio_ancestral_compone_tres_capas() {
        let conn = mem();
        let now = 86_401_800_i64; // C1 = C2 = 86_400_000 (00:30 del día 1000)
        let start = now - 800 * 86_400; // = 17_281_800, fuera de retención de horas (730d)
        conn.execute_batch(
            "INSERT INTO day_iface VALUES (17193600, 'eth0', 999, 99);   -- el día anterior → fuera
             INSERT INTO day_iface VALUES (17280000, 'eth0', 40, 4);     -- start cae 30 min dentro → cuenta
             INSERT INTO day_iface VALUES (17366400, 'eth0', 50, 5);     -- dentro
             INSERT INTO day_iface VALUES (86313600, 'eth0', 300, 30);   -- día 999, dentro de [start, C1)
             INSERT INTO hour_iface VALUES (86396400, 'eth0', 888, 88);  -- su día YA está en day → no double-count
             INSERT INTO minute_iface VALUES (86401200, 'eth0', 10, 1);  -- hora en curso",
        )
        .unwrap();
        let rows = query_total(&conn, start, now, now).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].rx, rows[0].tx), (400, 40)); // 40+50+300+10
    }

    #[test]
    fn query_total_ventana_reciente_solo_minutos() {
        let conn = mem();
        let now = 200_000_i64;
        conn.execute_batch(
            "INSERT INTO minute_iface VALUES (199800, 'eth0', 10, 1);
             INSERT INTO minute_iface VALUES (199860, 'wlan0', 20, 2);",
        )
        .unwrap();
        let rows = query_total(&conn, now - 600, now, now).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].iface, "eth0");
        assert_eq!(rows[1].iface, "wlan0");
    }

    // ─────────────────────────────────────────────────────────────────────
    // REPLAY BUG: reproducción empírica de los dos escenarios originales
    // ─────────────────────────────────────────────────────────────────────
    //
    // BUG ORIGINAL: query_total perdía el fragmento de cabeza de ventanas
    // no alineadas a fronteras UTC:
    //   - "1h cruzando frontera" devolvía 10 de 40 bytes (−75%)
    //   - "ayer" en UTC-5 devolvía ~21% de los bytes reales (−79%)
    //
    // FIX: tres ramas por antigüedad de start. start dentro de los últimos
    // 90d → Rama 1 (solo minute_iface) → exacta para cualquier frontera.
    // ─────────────────────────────────────────────────────────────────────

    /// Escenario 1: `total 1h` cruzando frontera de hora.
    ///
    /// Geometría:
    ///   now = 1_749_000_000
    ///   C2  = 1_748_998_800  (inicio hora en curso; now−C2 = 1200s = 20 min)
    ///   start = now−3600 = 1_748_996_400  (en la hora anterior, cruza C2)
    ///
    /// Minutos en [start, now):
    ///   Cabeza [start, C2): ts+60 →10rx, ts+600 →20rx, C2−60 →30rx
    ///   Cola   [C2, now):   C2+60  →40rx, C2+600 →50rx, C2+1140→60rx
    ///   Total esperado: rx=210, tx=21
    ///
    /// También se insertan:
    ///   - Un minuto FUERA de ventana (start−60): no debe contarse.
    ///   - Una fila en hour_iface de esa hora: Rama 1 la ignora (no double-count).
    ///
    /// El bug viejo devolvería solo los 3 minutos de la cola (rx=150) porque la
    /// lógica no consultaba minute_iface para la cabeza pre-C2.
    /// Con el fix: Rama 1 (start>=m0) → solo minute_iface → rx=210 exacto.
    #[test]
    fn replay_bug_1h_cruzando_frontera_de_hora() {
        let conn = mem();

        let now: i64 = 1_749_000_000;
        let c2: i64 = now - now.rem_euclid(3_600); // 1_748_998_800
        let start: i64 = now - 3_600; // 1_748_996_400

        // Sanity: start en hora anterior, dentro de retención de minutos (Rama 1)
        assert!(start < c2, "start debe cruzar C2");
        let m0 = now - MINUTE_RETENTION_SECS;
        assert!(start >= m0, "start debe estar en Rama 1 (≤90d)");

        conn.execute_batch(&format!(
            // Cabeza (hora anterior, antes de C2)
            "INSERT INTO minute_iface VALUES ({c2m60},  'eth0', 10, 1);
             INSERT INTO minute_iface VALUES ({c2m3000},'eth0', 20, 2);
             INSERT INTO minute_iface VALUES ({c2m60b}, 'eth0', 30, 3);
             -- Cola (hora en curso, después de C2)
             INSERT INTO minute_iface VALUES ({c2p60},  'eth0', 40, 4);
             INSERT INTO minute_iface VALUES ({c2p600}, 'eth0', 50, 5);
             INSERT INTO minute_iface VALUES ({c2p1140},'eth0', 60, 6);
             -- Fuera de ventana: no debe contarse
             INSERT INTO minute_iface VALUES ({before}, 'eth0', 999, 99);
             -- En hour_iface de esa hora: Rama 1 lo ignora
             INSERT INTO hour_iface   VALUES ({hbucket},'eth0', 777, 77);",
            c2m60 = start + 60,
            c2m3000 = start + 600,
            c2m60b = c2 - 60,
            c2p60 = c2 + 60,
            c2p600 = c2 + 600,
            c2p1140 = c2 + 1_140,
            before = start - 60,
            hbucket = c2 - 3_600,
        ))
        .unwrap();

        let rows = query_total(&conn, start, now, now).unwrap();

        let expected_rx: u64 = 10 + 20 + 30 + 40 + 50 + 60; // 210
        let expected_tx: u64 = 1 + 2 + 3 + 4 + 5 + 6; // 21

        assert_eq!(rows.len(), 1, "exactamente 1 interfaz (eth0)");
        assert_eq!(
            rows[0].rx, expected_rx,
            "replay_bug: Escenario 1 rx — esperado={expected_rx}, obtenido={} \
             (pérdida de cabeza si obtenido<expected_rx)",
            rows[0].rx
        );
        assert_eq!(
            rows[0].tx, expected_tx,
            "replay_bug: Escenario 1 tx — esperado={expected_tx}, obtenido={}",
            rows[0].tx
        );
    }

    /// Escenario 1b: distribución 3:1 que reproduce la proporción exacta del bug.
    ///
    /// 4 minutos de 10rx cada uno (3 en la cabeza, 1 en la cola).
    /// Bug viejo: devolvía solo 10rx (la cola, −75%).
    /// Fix correcto: devuelve 40rx.
    #[test]
    fn replay_bug_1h_proporcion_original_75_pct() {
        let conn = mem();

        let now: i64 = 1_749_000_000;
        let c2: i64 = now - now.rem_euclid(3_600);
        let start: i64 = now - 3_600;

        conn.execute_batch(&format!(
            "INSERT INTO minute_iface VALUES ({}, 'eth0', 10, 0);
             INSERT INTO minute_iface VALUES ({}, 'eth0', 10, 0);
             INSERT INTO minute_iface VALUES ({}, 'eth0', 10, 0);
             INSERT INTO minute_iface VALUES ({}, 'eth0', 10, 0);",
            start + 120,
            start + 600,
            c2 - 120,
            c2 + 120,
        ))
        .unwrap();

        let rows = query_total(&conn, start, now, now).unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].rx, 40,
            "replay_bug: proporción 75% — esperado=40, obtenido={} \
             (el bug viejo devolvía solo 10, −75%)",
            rows[0].rx
        );
    }

    /// Escenario 2: `ayer` en UTC-5 (Ecuador, sin DST).
    ///
    /// Geometría:
    ///   UTC-5: medianoche local = 05:00 UTC
    ///   "ayer" = 2026-06-10T00:00 local → 2026-06-11T00:00 local
    ///          = 2026-06-10T05:00 UTC   → 2026-06-11T05:00 UTC
    ///   start_ayer = 1_781_067_600  (2026-06-10T00:00 ECT = 05:00 UTC)
    ///   end_ayer   = start + 86_400 = 1_781_154_000
    ///   now        = 2026-06-11T15:00 UTC = 1_781_190_000
    ///
    /// 24 minutos (uno por hora local), bytes: rx = h*100+50, tx = h*10+5
    ///   Total rx = Σ(h=0..23)(h*100+50) = 100*276 + 1200 = 28_800
    ///   Total tx = Σ(h=0..23)(h*10+5)  = 10*276 + 120   = 2_880
    ///
    /// start_ayer >= m0 (dentro de 90d) → Rama 1 → solo minute_iface → exacto.
    /// Bug viejo: devolvía ~21% (≈5000 de 24000 bytes en la variante uniforme).
    #[test]
    fn replay_bug_ayer_utc_minus_5() {
        let conn = mem();

        // Base del día 2026-06-10T00:00 UTC (verificado: 1_781_049_600)
        let dia_2026_06_10_utc: i64 = 1_781_049_600;
        let start_ayer: i64 = dia_2026_06_10_utc + 5 * 3_600; // 1_781_067_600
        let end_ayer: i64 = start_ayer + 86_400; // 1_781_154_000
        let now: i64 = dia_2026_06_10_utc + 86_400 + 15 * 3_600; // 1_781_190_000

        // Verificar geometría
        let m0 = now - MINUTE_RETENTION_SECS;
        assert!(start_ayer >= m0, "start_ayer debe estar en Rama 1 (≤90d)");
        assert!(end_ayer < now, "end_ayer debe estar en el pasado");

        // 24 minutos distribuidos por las 24 horas locales de "ayer"
        for h in 0i64..24 {
            let ts = start_ayer + h * 3_600 + 1_800; // minuto 30 de cada hora local
            let rx = (h * 100 + 50) as u64;
            let tx = (h * 10 + 5) as u64;
            conn.execute(
                "INSERT INTO minute_iface VALUES (?1, 'eth0', ?2, ?3)",
                params![ts, rx, tx],
            )
            .unwrap();
        }

        // Minutos fuera de ventana: no deben contarse
        conn.execute_batch(&format!(
            "INSERT INTO minute_iface VALUES ({}, 'eth0', 9999, 999);
             INSERT INTO minute_iface VALUES ({}, 'eth0', 9999, 999);",
            start_ayer - 60,
            end_ayer + 60,
        ))
        .unwrap();

        let expected_rx: u64 = (0i64..24).map(|h| h * 100 + 50).sum::<i64>() as u64; // 28_800
        let expected_tx: u64 = (0i64..24).map(|h| h * 10 + 5).sum::<i64>() as u64; // 2_880

        let rows = query_total(&conn, start_ayer, end_ayer, now).unwrap();

        assert_eq!(rows.len(), 1, "exactamente 1 interfaz (eth0)");
        assert_eq!(
            rows[0].rx,
            expected_rx,
            "replay_bug: Escenario 2 rx — esperado={expected_rx}, obtenido={} \
             (el bug viejo devolvía ~21% = {})",
            rows[0].rx,
            expected_rx * 21 / 100
        );
        assert_eq!(
            rows[0].tx, expected_tx,
            "replay_bug: Escenario 2 tx — esperado={expected_tx}, obtenido={}",
            rows[0].tx
        );
    }

    #[test]
    fn query_series_minuto_agrega_por_cubo_y_suma_ifaces() {
        let conn = mem();
        let now = 200_000_i64;
        conn.execute_batch(
            "INSERT INTO minute_iface VALUES (199800, 'eth0', 10, 1);
             INSERT INTO minute_iface VALUES (199800, 'wlan0', 5, 1);
             INSERT INTO minute_iface VALUES (199860, 'eth0', 20, 2);",
        )
        .unwrap();
        let pts = query_series(&conn, 199_700, now, Bucket::Minute, now).unwrap();
        assert_eq!(pts.len(), 2);
        assert_eq!((pts[0].ts, pts[0].rx, pts[0].tx), (199_800, 15, 2));
        assert_eq!((pts[1].ts, pts[1].rx, pts[1].tx), (199_860, 20, 2));
    }

    #[test]
    fn query_series_hora_rebucketiza_desde_minutos() {
        let conn = mem();
        let now = 200_000_i64;
        conn.execute_batch(
            "INSERT INTO minute_iface VALUES (194460, 'eth0', 10, 1);
             INSERT INTO minute_iface VALUES (195000, 'eth0', 20, 2);
             INSERT INTO minute_iface VALUES (198060, 'eth0', 30, 3);",
        )
        .unwrap();
        let pts = query_series(&conn, 194_400, now, Bucket::Hour, now).unwrap();
        assert_eq!(pts.len(), 2);
        assert_eq!((pts[0].ts, pts[0].rx, pts[0].tx), (194_400, 30, 3));
        assert_eq!((pts[1].ts, pts[1].rx, pts[1].tx), (198_000, 30, 3));
    }

    #[test]
    fn query_series_bucket_demasiado_fino_para_rango_viejo_es_error() {
        let conn = mem();
        let now = 86_401_800_i64;
        let start = now - 100 * 86_400; // fuera de retención de minutos → fuente = hora
        let res = query_series(&conn, start, now, Bucket::Minute, now);
        assert!(res.is_err(), "minuto sobre fuente de hora debe ser error");
    }

    #[test]
    fn query_series_dia_desde_capa_dia() {
        let conn = mem();
        let now = 86_401_800_i64;
        let start = now - 800 * 86_400; // fuera de retención de horas → fuente = día
        conn.execute_batch(
            "INSERT INTO day_iface VALUES (17366400, 'eth0', 50, 5);
             INSERT INTO day_iface VALUES (17452800, 'eth0', 70, 7);",
        )
        .unwrap();
        let pts = query_series(&conn, start, now, Bucket::Day, now).unwrap();
        assert_eq!(pts.len(), 2);
        assert_eq!((pts[0].ts, pts[0].rx), (17_366_400, 50));
        assert_eq!((pts[1].ts, pts[1].rx), (17_452_800, 70));
    }

    #[test]
    fn query_series_hora_desde_capa_hora() {
        let conn = mem();
        let now = 86_401_800_i64;
        let start = now - 100 * 86_400; // fuera de retención de minutos → fuente = hour_iface
        conn.execute_batch(
            "INSERT INTO hour_iface VALUES (77763600, 'eth0', 100, 10);
             INSERT INTO hour_iface VALUES (77767200, 'eth0', 40, 4);",
        )
        .unwrap();
        let pts = query_series(&conn, start, now, Bucket::Hour, now).unwrap();
        assert_eq!(pts.len(), 2);
        assert_eq!((pts[0].ts, pts[0].rx, pts[0].tx), (77_763_600, 100, 10));
        assert_eq!((pts[1].ts, pts[1].rx, pts[1].tx), (77_767_200, 40, 4));
    }

    #[test]
    fn query_series_rango_vacio_devuelve_vacio() {
        let conn = mem();
        let now = 200_000_i64;
        let pts = query_series(&conn, 100_000, 100_600, Bucket::Minute, now).unwrap();
        assert!(pts.is_empty());
    }

    #[test]
    fn query_total_apps_rama_reciente_exacta() {
        let conn = mem();
        let now = 200_000_i64;
        conn.execute_batch(
            "INSERT INTO minute_app VALUES (197940, 'firefox', 20, 2);
             INSERT INTO minute_app VALUES (198060, 'firefox', 30, 3);
             INSERT INTO minute_app VALUES (198060, 'spotify', 7, 1);
             INSERT INTO hour_app VALUES (194400, 'firefox', 777, 77); -- ya rolada: no double-count",
        )
        .unwrap();
        let rows = query_total_apps(&conn, 196_400, now, now).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].app, "firefox");
        assert_eq!((rows[0].rx, rows[0].tx), (50, 5));
        assert_eq!((rows[1].rx, rows[1].tx), (7, 1));
    }

    /// Escenario 2b: variante con 24 000 bytes uniformes (proporción original del bug).
    ///
    /// 24 minutos × 1000rx = 24_000 total.
    /// Bug viejo: devolvía ~5000 (−79%). Fix: devuelve 24_000 exactos.
    #[test]
    fn replay_bug_ayer_proporcion_original_79_pct() {
        let conn = mem();

        let dia_2026_06_10_utc: i64 = 1_781_049_600;
        let start_ayer: i64 = dia_2026_06_10_utc + 5 * 3_600;
        let end_ayer: i64 = start_ayer + 86_400;
        let now: i64 = dia_2026_06_10_utc + 86_400 + 15 * 3_600;

        for h in 0i64..24 {
            let ts = start_ayer + h * 3_600 + 1_800;
            conn.execute(
                "INSERT INTO minute_iface VALUES (?1, 'eth0', 1000, 0)",
                params![ts],
            )
            .unwrap();
        }

        let rows = query_total(&conn, start_ayer, end_ayer, now).unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].rx, 24_000,
            "replay_bug: proporción 79% — esperado=24000, obtenido={} \
             (el bug viejo devolvía ~5000, −79%)",
            rows[0].rx
        );
    }

    /// Un minuto con una interfaz física, una VPN, una app y sus hosts.
    fn mide(p: &mut Pendiente, ts: i64, rx: u64, hosts: &[(&str, u64)]) {
        p.avanzar(ts);
        let iface = |iface: &str, rx| IfaceDelta {
            iface: iface.into(),
            rx,
            tx: 1,
        };
        p.sumar_ifaces(&[iface("eth0", rx), iface("wg0", 7)]);
        p.sumar_reparto(&crate::sensor::Reparto {
            apps: vec![AppDelta {
                app: "ff".into(),
                rx: hosts.iter().map(|h| h.1).sum(),
                tx: 0,
            }],
            hosts: hosts
                .iter()
                .map(|(host, rx)| AppRemoteDelta {
                    app: "ff".into(),
                    host: host.to_string(),
                    rx: *rx,
                    tx: 0,
                })
                .collect(),
        });
    }

    fn vuelca(conn: &Connection, p: &Mutex<Pendiente>) {
        let lote = candado(p).por_guardar();
        preparar(conn, &lote, &BTreeMap::new())
            .unwrap()
            .commit()
            .unwrap();
        candado(p).quitar(lote.len());
    }

    #[test]
    fn el_minuto_en_curso_ya_cuenta_en_todas_las_consultas() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("t.db");
        let escritor = storage::open(&ruta).unwrap();
        let p = Mutex::new(Pendiente::default());
        let (now, clases) = (200_045_i64, Clases::default());
        mide(
            &mut candado(&p),
            199_920,
            100,
            &[("a.com", 60), ("b.com", 40)],
        );
        candado(&p).avanzar(199_980);
        vuelca(&escritor, &p); // el primero, en la base
        mide(&mut candado(&p), 199_980, 10, &[("b.com", 10)]); // cerrado, sin guardar
        mide(&mut candado(&p), 200_040, 5, &[("c.com", 5)]); // en curso

        con_foto(&ruta, &p, |foto| {
            let total = foto.total(0, now, now).unwrap();
            assert_eq!((total[0].iface.as_str(), total[0].rx), ("eth0", 115));
            assert_eq!(foto.apps(0, now, now).unwrap()[0].rx, 115);
            let hosts: Vec<_> = foto
                .hosts(0, now, None, now)
                .unwrap()
                .into_iter()
                .map(|h| (h.host, h.rx))
                .collect();
            let esperado = [("a.com", 60), ("b.com", 50), ("c.com", 5)];
            assert_eq!(hosts, esperado.map(|(h, n)| (h.to_string(), n)));
            assert_eq!(foto.hosts(0, now, Some("ff"), now).unwrap().len(), 3);
            assert!(foto.hosts(0, now, Some("otra"), now).unwrap().is_empty());
            let serie = foto.serie(0, now, Bucket::Minute, &clases, now).unwrap();
            let puntos: Vec<_> = serie.iter().map(|s| (s.ts, s.rx)).collect();
            assert_eq!(puntos, [(199_920, 100), (199_980, 10), (200_040, 5)]);
            // Un rango que acaba antes no lo incluye.
            assert_eq!(foto.total(0, 199_980, now).unwrap()[0].rx, 100);
            assert_eq!(foto.total(199_980, 200_040, now).unwrap()[0].rx, 10);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn con_demasiados_hosts_distintos_la_memoria_no_crece_y_el_total_es_exacto() {
        let conn = mem();
        conn.execute_batch(
            "INSERT INTO minute_app_remote
               WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 4999)
               SELECT 60 + i / 50 * 60, 'ff', 'h' || i, iif(i % 1000 = 7, 100000, 1 + i % 3), 1
                 FROM n",
        )
        .unwrap();
        // Una fila «(otros)» que llega con el mapa ya lleno se suma a la que se esté formando.
        conn.execute_batch(
            "INSERT INTO minute_app_remote VALUES (999960, 'ff', '(otros)', 50, 5);
             INSERT INTO minute_app_remote VALUES (999960, 'gg', '(otros)', 50, 5);",
        )
        .unwrap();
        let mut stmt = conn
            .prepare("SELECT remote, rx, tx FROM minute_app_remote ORDER BY ts")
            .unwrap();
        let entero = sumar_filas(stmt.query([]).unwrap(), usize::MAX).unwrap();
        let acotado = sumar_filas(stmt.query([]).unwrap(), 300).unwrap();
        assert_eq!(entero.len(), 5_001);
        assert!(acotado.len() <= 301, "{}", acotado.len());
        let total = |m: &HashMap<String, (u64, u64)>| {
            let mut t = (0, 0);
            m.values().for_each(|s| sumar(&mut t, *s));
            t
        };
        assert_eq!(total(&acotado), total(&entero));
        // Justo al llegar al tope, también.
        for tope in 4_990..=5_001 {
            let m = sumar_filas(stmt.query([]).unwrap(), tope).unwrap();
            assert_eq!(total(&m), total(&entero), "tope {tope}");
        }
        // Con todos empatados también se libera la mitad, no uno: si no, cada fila nueva
        // obligaría a repasarlos todos.
        let mut iguales: HashMap<_, _> = (0..1_000).map(|i| (format!("h{i}"), (5, 1))).collect();
        juntar_los_menores(&mut iguales);
        assert_eq!(iguales.len(), 501);
        assert_eq!(total(&iguales), (5_000, 1_000));
        // Y si unos pocos son mayores, son los que se quedan.
        let mut casi: HashMap<_, _> = (0..1_000)
            .map(|i| (format!("h{i}"), (if i < 400 { 9 } else { 5 }, 1)))
            .collect();
        juntar_los_menores(&mut casi);
        assert_eq!(casi.len(), 501);
        assert!((0..400).all(|i| casi.contains_key(&format!("h{i}"))));
        for i in [7, 1_007, 2_007, 3_007, 4_007] {
            assert_eq!(
                acotado[&format!("h{i}")],
                (100_000, 1),
                "los grandes no se pierden"
            );
        }
    }

    #[test]
    fn un_host_pendiente_compite_por_el_top() {
        let conn = mem();
        let mut batch = String::new();
        for i in 0..TOPE_HOSTS + 50 {
            batch.push_str(&format!(
                "INSERT INTO minute_app_remote VALUES (60,'ff','h{i}.example',{},0);",
                1_000 - i
            ));
        }
        conn.execute_batch(&batch).unwrap();
        let mut p = Pendiente::default();
        // Uno que ya estaba, más abajo del tope, y uno nuevo: los dos saltan arriba.
        mide(
            &mut p,
            120,
            0,
            &[("h540.example", 9_000), ("nuevo.example", 8_000)],
        );
        let foto = Foto {
            conn: &conn,
            sin_guardar: p.copiar(),
        };
        let filas = foto.hosts(0, 200, None, 200).unwrap();
        let de = |h: &str| filas.iter().find(|f| f.host == h).map(|f| f.rx);
        assert_eq!(filas.len(), TOPE_HOSTS + 1);
        // «(otros)» también se ordena por su tráfico: aquí son 52 hosts pequeños.
        let primeros: Vec<&str> = filas[..3].iter().map(|f| f.host.as_str()).collect();
        assert_eq!(primeros, ["(otros)", "h540.example", "nuevo.example"]);
        assert_eq!(de("h540.example"), Some(9_000 + 1_000 - 540));
        assert_eq!(de("h498.example"), None, "dos cedieron su sitio");
        let suma: u64 = filas.iter().map(|f| f.rx).sum();
        let guardado: u64 = (0..TOPE_HOSTS as u64 + 50).map(|i| 1_000 - i).sum();
        assert_eq!(suma, guardado + 17_000);
    }

    #[test]
    fn la_serie_solo_suma_lo_que_cuenta_aunque_haya_cientos_de_interfaces() {
        let conn = mem();
        let now = 200 * DIA + 5_400;
        // Dos días; cada hora, 40 contenedores distintos.
        conn.execute_batch(&format!(
            "INSERT INTO minute_iface
               WITH RECURSIVE m(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM m WHERE i < 2879),
                              v(j) AS (SELECT 0 UNION ALL SELECT j + 1 FROM v WHERE j < 40)
               SELECT {} + i * 60, iif(j = 40, 'eno1', 'veth' || (i / 60 * 40 + j)),
                      iif(j = 40, 10, 99), 1 FROM m, v",
            now - 2 * DIA
        ))
        .unwrap();
        crate::rollup::maintain(&conn, now).unwrap();
        let foto = Foto::sola(&conn);
        for (a, cubo) in [(now - 2 * DIA, Bucket::Hour), (now - 5_000, Bucket::Minute)] {
            let serie = foto.serie(a, now, cubo, &Clases::default(), now).unwrap();
            let suma: u64 = serie.iter().map(|p| p.rx).sum();
            let total = Clases::default().total(&foto.total(a, now, now).unwrap());
            assert_eq!(suma, total.0);
            assert!(suma > 0);
        }
        // En una máquina sin tarjetas (un contenedor) cuentan todas menos el loopback.
        conn.execute("DELETE FROM minute_iface WHERE iface = 'eno1'", [])
            .unwrap();
        conn.execute("DELETE FROM hour_iface WHERE iface = 'eno1'", [])
            .unwrap();
        let serie = foto
            .serie(now - DIA, now, Bucket::Hour, &Clases::default(), now)
            .unwrap();
        assert_eq!(serie.iter().map(|p| p.rx).sum::<u64>(), 1_440 * 40 * 99);
    }

    #[test]
    fn la_interfaz_que_solo_estuvo_un_rato_tambien_sale_en_la_serie() {
        // Nombres y serie salen de capas distintas: los bordes no deben dejar fuera a una
        // tarjeta que solo existió en el último trozo de una hora.
        let conn = mem();
        let now = 200 * DIA + 5 * HORA;
        let borde = now - DIA; // en punto
        conn.execute_batch(&format!(
            "INSERT INTO minute_iface VALUES ({}, 'enxusb', 10, 1);
             INSERT INTO minute_iface VALUES ({}, 'ethviejo', 20, 2);",
            borde + 1_200,
            now - 60,
        ))
        .unwrap();
        crate::rollup::maintain(&conn, now).unwrap();
        let (foto, clases) = (Foto::sola(&conn), Clases::default());
        let rx = |a, b| -> u64 {
            let s = foto.serie(a, b, Bucket::Minute, &clases, now).unwrap();
            s.iter().map(|p| p.rx).sum()
        };
        assert_eq!(rx(borde + 1_200, borde + 1_260), 10);
        assert_eq!(rx(borde, borde + 1_201), 10);
        assert_eq!(rx(now - 60, now), 20);
    }
}
