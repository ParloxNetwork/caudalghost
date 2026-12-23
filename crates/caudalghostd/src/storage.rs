//! La base SQLite: esquema, apertura y escritura. Las consultas están en `consulta`.

use crate::pendiente::{Fila, FilaHost, Minuto};
use crate::tramos::{piso, Capas, Marcas, DIA, HORA};
use caudalghost_core::iface::{Clase, Clases};
use caudalghost_core::retention::{
    HOUR_RETENTION_SECS, MINUTE_RETENTION_SECS, REMOTE_HOUR_RETENTION_SECS,
    REMOTE_MINUTE_RETENTION_SECS,
};
use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Lo que se espera por la base si otro la tiene ocupada. Poco: quien escribe es el mismo
/// hilo que mide, y lo que no entre ahora entra al minuto siguiente.
const ESPERA: Duration = Duration::from_millis(250);

/// Una familia de tablas con una sola dimensión: interfaces o apps.
pub struct Family {
    /// Columna del nombre.
    pub dim: &'static str,
    pub capas: Capas,
    /// Sus filas dentro de un minuto.
    pub filas: fn(&Minuto) -> &[Fila],
}

pub const IFACE_FAMILY: Family = Family {
    dim: "iface",
    capas: Capas {
        minuto: "minute_iface",
        hora: "hour_iface",
        dia: "day_iface",
        ret_minuto: MINUTE_RETENTION_SECS,
        ret_hora: HOUR_RETENTION_SECS,
        marca_hora: "hour_watermark",
        marca_dia: "day_watermark",
        poda_minuto: "minute_pruned",
        poda_hora: "hour_pruned",
    },
    filas: |m| &m.ifaces,
};

pub const APP_FAMILY: Family = Family {
    dim: "app",
    capas: Capas {
        minuto: "minute_app",
        hora: "hour_app",
        dia: "day_app",
        ret_minuto: MINUTE_RETENTION_SECS,
        ret_hora: HOUR_RETENTION_SECS,
        marca_hora: "hour_watermark_app",
        marca_dia: "day_watermark_app",
        poda_minuto: "minute_pruned_app",
        poda_hora: "hour_pruned_app",
    },
    filas: |m| &m.apps,
};

/// Capas de la dimensión host: es la más cara, así que se conserva menos tiempo.
pub const REMOTE_CAPAS: Capas = Capas {
    minuto: "minute_app_remote",
    hora: "hour_app_remote",
    dia: "day_app_remote",
    ret_minuto: REMOTE_MINUTE_RETENTION_SECS,
    ret_hora: REMOTE_HOUR_RETENTION_SECS,
    marca_hora: "hour_watermark_app_remote",
    marca_dia: "day_watermark_app_remote",
    poda_minuto: "minute_pruned_app_remote",
    poda_hora: "hour_pruned_app_remote",
};

/// Hosts que se guardan por app en cada minuto, hora o día; el resto va a «(otros)».
pub const HOSTS_POR_APP: usize = 50;

/// Segundo nivel que, bajo un dominio de país, es un sufijo y no un sitio: `com.ec`,
/// `gob.ec`, `co.uk`. Lista curada, no la Public Suffix List completa (por tamaño).
const SEGUNDO_NIVEL: &[&str] = &[
    "ac", "co", "com", "edu", "go", "gob", "gouv", "gov", "gub", "mil", "ne", "net", "or", "org",
];

/// Los que solo lo son en ese país. (Ponerlos arriba rompería sitios normales: `id.au`
/// es un sufijo, pero `id.me` es una empresa.)
const SEGUNDO_NIVEL_PAIS: &[(&str, &[&str])] = &[
    ("ar", &["int", "tur"]),
    ("at", &["gv"]),
    ("au", &["asn", "id"]),
    (
        "br",
        &[
            "adv", "art", "blog", "eng", "ind", "inf", "jus", "leg", "med", "mp", "tv",
        ],
    ),
    ("ec", &["fin", "info", "k12", "med", "pro"]),
    ("es", &["nom"]),
    ("fr", &["asso", "nom"]),
    ("id", &["sch", "web"]),
    ("il", &["k12", "muni"]),
    ("in", &["firm", "gen", "ind", "nic", "res"]),
    ("jp", &["ad", "ed", "gr", "lg"]),
    ("kr", &["pe", "re"]),
    ("nz", &["gen", "govt", "school"]),
    ("pe", &["nom"]),
    ("th", &["in", "mi"]),
    ("tr", &["bel", "gen", "k12", "web"]),
    ("tw", &["idv"]),
    ("uk", &["ltd", "me", "nhs", "plc", "police", "sch"]),
    ("ve", &["info", "web"]),
    ("za", &["law", "nom", "school", "web"]),
];

/// ¿`segundo.tld` es un sufijo bajo el que se registran dominios?
fn es_sufijo_publico(segundo: &str, tld: &str) -> bool {
    tld.len() == 2
        && (SEGUNDO_NIVEL.contains(&segundo)
            || SEGUNDO_NIVEL_PAIS
                .iter()
                .any(|(pais, propios)| *pais == tld && propios.contains(&segundo)))
}

/// Dominio registrable (eTLD+1) de un host. IPs y hosts sin punto se devuelven
/// tal cual. Aproximación ligera: bajo un sufijo de país (`gob.ec`) → 3 labels; resto →
/// últimos 2 labels.
pub fn etld1(host: &str) -> String {
    if host.parse::<IpAddr>().is_ok() || !host.contains('.') {
        return host.to_string();
    }
    let labels: Vec<&str> = host.trim_end_matches('.').split('.').collect();
    let n = labels.len();
    if n <= 2 {
        return labels.join(".");
    }
    let last2 = format!("{}.{}", labels[n - 2], labels[n - 1]);
    if es_sufijo_publico(labels[n - 2], labels[n - 1]) {
        format!("{}.{}", labels[n - 3], last2)
    } else {
        last2
    }
}

/// Etiqueta sintética para la cola agregada del top-N (todo lo que no entra).
pub const OTROS: &str = "(otros)";

/// Aplica el tope top-N por app: por cada app conserva los N remotos de mayor
/// (rx+tx); la cola se agrega en un único remoto "(otros)". Función pura.
///
/// **Idempotente ante una cola preexistente.** Si el input YA contiene una clave
/// `(app, "(otros)")` —porque proviene de una capa con top-N ya aplicado, p. ej.
/// el rollup minuto→hora que lee `minute_app_remote`— esa fila NO compite por un
/// puesto del top-N ni se reemite duplicada: se aparta y la cola nueva se funde
/// sobre ella, emitiendo SIEMPRE una sola `"(otros)"` por app. Reaplicar la
/// función sobre su propia salida deja totales y filas idénticos.
///
/// Esta es la garantía que evita el crash-loop por PK duplicada en el rollup
/// app_remote multinivel (regresión 2026-06-16): sin ella, una `"(otros)"` ya
/// plegada que reentra al top-N produce DOS filas para el mismo `(ts, app)`.
pub fn apply_top_n(
    acc: HashMap<(String, String), (u64, u64)>,
    n: usize,
) -> Vec<(String, String, u64, u64)> {
    // Separa hosts reales (a rankear) de la cola "(otros)" preexistente por app.
    let mut reales: HashMap<String, Vec<(String, u64, u64)>> = HashMap::new();
    let mut otros_seed: HashMap<String, (u64, u64)> = HashMap::new();
    for ((app, remote), (rx, tx)) in acc {
        if remote == OTROS {
            let e = otros_seed.entry(app).or_default();
            e.0 += rx;
            e.1 += tx;
        } else {
            reales.entry(app).or_default().push((remote, rx, tx));
        }
    }
    let mut out = Vec::new();
    for (app, mut remotes) in reales {
        remotes.sort_by_key(|r| std::cmp::Reverse(r.1 + r.2));
        // La cola parte de la "(otros)" preexistente (si la había) y le suma lo
        // que sobra del top-N. Así nunca se emite una segunda fila "(otros)".
        let mut otros = otros_seed.remove(&app).unwrap_or((0, 0));
        for (i, (remote, rx, tx)) in remotes.into_iter().enumerate() {
            if i < n {
                out.push((app.clone(), remote, rx, tx));
            } else {
                otros.0 += rx;
                otros.1 += tx;
            }
        }
        if otros != (0, 0) {
            out.push((app, OTROS.to_string(), otros.0, otros.1));
        }
    }
    // Apps cuya única presencia era una fila "(otros)" (sin hosts reales).
    for (app, otros) in otros_seed {
        if otros != (0, 0) {
            out.push((app, OTROS.to_string(), otros.0, otros.1));
        }
    }
    out
}

/// Abre la base para escribir en ella, y crea lo que falte.
pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    migrate(&conn)?;
    conn.busy_timeout(ESPERA)?;
    Ok(conn)
}

/// Abre la base solo para consultarla. No espera a quien escribe (WAL), ni le estorba.
pub fn abrir_lectura(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(ESPERA)?;
    Ok(conn)
}

/// ¿El error dice que el archivo está dañado? Que falte permiso o sitio, o que otro lo
/// tenga ocupado, no lo es.
pub fn es_corrupcion(e: &anyhow::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
    e.downcast_ref::<rusqlite::Error>()
        .and_then(|e| e.sqlite_error_code())
        .is_some_and(|c| matches!(c, DatabaseCorrupt | NotADatabase))
}

/// Abre la base; si está dañada, la aparta y empieza otra.
/// Política del spec: avisar, nunca inventar datos.
pub fn open_or_recover(path: &Path) -> anyhow::Result<Connection> {
    use anyhow::Context as _;
    match open(path).map_err(anyhow::Error::from) {
        Err(e) if es_corrupcion(&e) => reemplazar(path, &e.to_string()),
        r => r.with_context(|| format!("no se pudo abrir {}", path.display())),
    }
}

/// Aparta una base dañada, con la fecha en el nombre por si se quiere recuperar algo de
/// ella, y abre una nueva en su sitio.
pub fn reemplazar(path: &Path, motivo: &str) -> anyhow::Result<Connection> {
    let con = |p: &Path, sufijo: &str| {
        let mut s = p.as_os_str().to_owned();
        s.push(sufijo);
        PathBuf::from(s)
    };
    let fecha = jiff::ZonedDateTime::now().strftime(".corrupt-%Y%m%d-%H%M%S");
    let aparte = con(path, &fecha.to_string());
    eprintln!(
        "caudalghostd: base dañada ({motivo}); la aparto en {} y empiezo otra",
        aparte.display()
    );
    std::fs::rename(path, &aparte)?;
    // Lo que aún no se había pasado al archivo principal va con él: no es de la base nueva.
    for sufijo in ["-wal", "-shm"] {
        match std::fs::rename(con(path, sufijo), con(&aparte, sufijo)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(open(path)?)
}

fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS minute_iface (
            ts INTEGER NOT NULL, iface TEXT NOT NULL,
            rx INTEGER NOT NULL, tx INTEGER NOT NULL,
            PRIMARY KEY (ts, iface)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS hour_iface (
            ts INTEGER NOT NULL, iface TEXT NOT NULL,
            rx INTEGER NOT NULL, tx INTEGER NOT NULL,
            PRIMARY KEY (ts, iface)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS day_iface (
            ts INTEGER NOT NULL, iface TEXT NOT NULL,
            rx INTEGER NOT NULL, tx INTEGER NOT NULL,
            PRIMARY KEY (ts, iface)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS minute_app (
            ts INTEGER NOT NULL, app TEXT NOT NULL,
            rx INTEGER NOT NULL, tx INTEGER NOT NULL,
            PRIMARY KEY (ts, app)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS hour_app (
            ts INTEGER NOT NULL, app TEXT NOT NULL,
            rx INTEGER NOT NULL, tx INTEGER NOT NULL,
            PRIMARY KEY (ts, app)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS day_app (
            ts INTEGER NOT NULL, app TEXT NOT NULL,
            rx INTEGER NOT NULL, tx INTEGER NOT NULL,
            PRIMARY KEY (ts, app)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS minute_app_remote (
            ts INTEGER NOT NULL, app TEXT NOT NULL, remote TEXT NOT NULL,
            rx INTEGER NOT NULL, tx INTEGER NOT NULL,
            PRIMARY KEY (ts, app, remote)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS hour_app_remote (
            ts INTEGER NOT NULL, app TEXT NOT NULL, remote TEXT NOT NULL,
            rx INTEGER NOT NULL, tx INTEGER NOT NULL,
            PRIMARY KEY (ts, app, remote)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS day_app_remote (
            ts INTEGER NOT NULL, app TEXT NOT NULL, remote TEXT NOT NULL,
            rx INTEGER NOT NULL, tx INTEGER NOT NULL,
            PRIMARY KEY (ts, app, remote)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS iface_clase (
            iface TEXT PRIMARY KEY, clase TEXT NOT NULL
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY, value INTEGER NOT NULL
        );",
    )
}

pub fn meta_get(conn: &Connection, key: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()
}

pub fn meta_set(conn: &Connection, key: &str, value: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Qué hay en cada capa de una familia.
pub fn leer_marcas(conn: &Connection, capas: &Capas) -> rusqlite::Result<Marcas> {
    let leer = |clave| Ok::<_, rusqlite::Error>(meta_get(conn, clave)?.unwrap_or(0));
    Ok(Marcas {
        hora: leer(capas.marca_hora)?,
        dia: leer(capas.marca_dia)?,
        sin_minutos: leer(capas.poda_minuto)?,
        sin_horas: leer(capas.poda_hora)?,
    })
}

/// Clases guardadas de todas las interfaces vistas alguna vez.
pub fn leer_clases(conn: &Connection) -> rusqlite::Result<Clases> {
    let mut stmt = conn.prepare_cached("SELECT iface, clase FROM iface_clase")?;
    let filas = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut clases = Clases::default();
    for fila in filas {
        let (iface, clave) = fila?;
        // Una clase desconocida (base de una versión posterior) se deduce por el nombre.
        if let Some(clase) = Clase::de_clave(&clave) {
            clases.poner(&iface, clase);
        }
    }
    Ok(clases)
}

/// Da por agregado todo hasta `now`, como lo deja el mantenimiento.
#[cfg(test)]
pub fn guardar_marcas_de_prueba(conn: &Connection, now: i64) {
    for capas in [&IFACE_FAMILY.capas, &APP_FAMILY.capas, &REMOTE_CAPAS] {
        meta_set(conn, capas.marca_hora, piso(now, HORA)).unwrap();
        meta_set(conn, capas.marca_dia, piso(now, DIA)).unwrap();
    }
}

/// Prepara una transacción que guarda minutos cerrados y clases de interfaz. Falta
/// confirmarla (con el candado de lo pendiente tomado: ver `pendiente`). O queda todo, o no
/// queda nada.
pub fn preparar<'c>(
    conn: &'c Connection,
    minutos: &[Arc<Minuto>],
    clases: &BTreeMap<String, Clase>,
) -> rusqlite::Result<Transaction<'c>> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for (iface, clase) in clases {
        tx.execute(
            "INSERT INTO iface_clase (iface, clase) VALUES (?1, ?2)
             ON CONFLICT(iface) DO UPDATE SET clase = excluded.clase",
            params![iface, clase.clave()],
        )?;
    }
    for fam in [&IFACE_FAMILY, &APP_FAMILY] {
        let marcas = leer_marcas(&tx, &fam.capas)?;
        for m in minutos {
            for (tabla, ts) in destinos(&fam.capas, marcas, m.ts) {
                sumar(&tx, tabla, fam.dim, ts, (fam.filas)(m))?;
            }
        }
    }
    let marcas = leer_marcas(&tx, &REMOTE_CAPAS)?;
    for m in minutos {
        for (tabla, ts) in destinos(&REMOTE_CAPAS, marcas, m.ts) {
            sumar_hosts(&tx, tabla, ts, &m.hosts)?;
        }
    }
    Ok(tx)
}

/// Dónde se suma un minuto: en su tabla y, si llega tarde (esa hora o ese día ya se
/// agregaron), también en ellas. Nada se agrega dos veces, así que si no, se perdería.
fn destinos(capas: &Capas, marcas: Marcas, ts: i64) -> impl Iterator<Item = (&'static str, i64)> {
    [
        Some((capas.minuto, ts)),
        (ts < marcas.hora).then_some((capas.hora, piso(ts, HORA))),
        (ts < marcas.dia).then_some((capas.dia, piso(ts, DIA))),
    ]
    .into_iter()
    .flatten()
}

/// Suma filas a lo que ya hubiera en `ts`.
fn sumar(
    tx: &Transaction,
    tabla: &str,
    dim: &str,
    ts: i64,
    filas: &[Fila],
) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare_cached(&format!(
        "INSERT INTO {tabla} (ts, {dim}, rx, tx) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(ts, {dim}) DO UPDATE SET rx = rx + excluded.rx, tx = tx + excluded.tx"
    ))?;
    for (nombre, rx, tx) in filas {
        stmt.execute(params![ts, nombre, rx, tx])?;
    }
    Ok(())
}

/// Suma hosts a los que ya hubiera en `ts`, sin pasar del tope por app.
fn sumar_hosts(tx: &Transaction, tabla: &str, ts: i64, filas: &[FilaHost]) -> rusqlite::Result<()> {
    let mut acc: HashMap<(String, String), (u64, u64)> = tx
        .prepare_cached(&format!(
            "SELECT app, remote, rx, tx FROM {tabla} WHERE ts = ?1"
        ))?
        .query_map([ts], |r| {
            Ok(((r.get(0)?, r.get(1)?), (r.get(2)?, r.get(3)?)))
        })?
        .collect::<Result<_, _>>()?;
    for (app, host, rx, tx) in filas {
        let e = acc.entry((app.clone(), host.clone())).or_default();
        e.0 += rx;
        e.1 += tx;
    }
    poner_hosts(tx, tabla, ts, acc)
}

/// Deja en `ts` exactamente estos hosts, con el tope por app.
pub fn poner_hosts(
    tx: &Transaction,
    tabla: &str,
    ts: i64,
    acc: HashMap<(String, String), (u64, u64)>,
) -> rusqlite::Result<()> {
    tx.execute(&format!("DELETE FROM {tabla} WHERE ts = ?1"), [ts])?;
    let mut stmt = tx.prepare_cached(&format!(
        "INSERT INTO {tabla} (ts, app, remote, rx, tx) VALUES (?1, ?2, ?3, ?4, ?5)"
    ))?;
    for (app, host, rx, tx) in apply_top_n(acc, HOSTS_POR_APP) {
        stmt.execute(params![ts, app, host, rx, tx])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        open(Path::new(":memory:")).unwrap()
    }

    fn minuto(ts: i64) -> Minuto {
        Minuto {
            ts,
            ifaces: vec![("eth0".into(), 100, 10)],
            apps: vec![("firefox".into(), 40, 4)],
            hosts: vec![("firefox".into(), "github.com".into(), 40, 4)],
        }
    }

    fn guardar(conn: &Connection, minutos: &[Minuto]) {
        let v: Vec<_> = minutos.iter().cloned().map(Arc::new).collect();
        preparar(conn, &v, &BTreeMap::new())
            .unwrap()
            .commit()
            .unwrap();
    }

    /// (filas, suma de rx, suma de tx) de una tabla.
    fn suma(conn: &Connection, tabla: &str) -> (i64, i64, i64) {
        conn.query_row(
            &format!("SELECT COUNT(*), TOTAL(rx), TOTAL(tx) FROM {tabla}"),
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, f64>(1)? as i64,
                    r.get::<_, f64>(2)? as i64,
                ))
            },
        )
        .unwrap()
    }

    #[test]
    fn etld1_reduce_dominios_y_respeta_ip() {
        assert_eq!(etld1("audio-fa.scdn.co"), "scdn.co");
        assert_eq!(etld1("api.spotify.com"), "spotify.com");
        assert_eq!(etld1("example.com"), "example.com");
        assert_eq!(etld1("www.bbc.co.uk"), "bbc.co.uk"); // sufijo de 2 niveles
        assert_eq!(etld1("1.2.3.4"), "1.2.3.4"); // IP intacta
        assert_eq!(etld1("(sin nombre)"), "(sin nombre)"); // sin punto, intacto
        assert_eq!(etld1("localhost"), "localhost");
    }

    #[test]
    fn etld1_no_confunde_el_sufijo_de_un_pais_con_un_sitio() {
        for (host, sitio) in [
            // Ecuador: antes todo el Estado era un solo host, «gob.ec».
            ("srienlinea.sri.gob.ec", "sri.gob.ec"),
            ("www.claro.com.ec", "claro.com.ec"),
            ("aula.espol.edu.ec", "espol.edu.ec"),
            ("www.bce.fin.ec", "bce.fin.ec"),
            ("www.google.com.ec", "google.com.ec"),
            // Resto de Latinoamérica y otros.
            ("www.gob.pe", "www.gob.pe"),
            ("apps.sunat.gob.pe", "sunat.gob.pe"),
            ("www.bps.gub.uy", "bps.gub.uy"),
            ("tramites.sat.gob.mx", "sat.gob.mx"),
            ("esaj.tjsp.jus.br", "tjsp.jus.br"),
            ("sede.renfe.com.es", "renfe.com.es"),
            ("www.impots.gouv.fr", "impots.gouv.fr"),
            ("a.b.or.jp", "b.or.jp"),
            ("a.b.go.kr", "b.go.kr"),
            ("a.b.govt.nz", "b.govt.nz"),
            ("www.nhsbsa.nhs.uk", "nhsbsa.nhs.uk"),
            // No son sufijos: dominios normales que se les parecen.
            ("api.id.me", "id.me"),
            ("abc.go.com", "go.com"),
            ("pro.example.ec", "example.ec"),
            ("static.docs.rs", "docs.rs"),
            ("gob.ec", "gob.ec"),
        ] {
            assert_eq!(etld1(host), sitio, "{host}");
        }
    }

    #[test]
    fn top_n_pliega_la_cola_en_otros_por_app() {
        let mut acc: HashMap<(String, String), (u64, u64)> = HashMap::new();
        acc.insert(("ff".into(), "a.com".into()), (100, 0));
        acc.insert(("ff".into(), "b.com".into()), (50, 0));
        acc.insert(("ff".into(), "c.com".into()), (10, 0));
        let mut out = apply_top_n(acc, 2);
        out.sort();
        assert!(out.contains(&("ff".to_string(), "a.com".to_string(), 100, 0)));
        assert!(out.contains(&("ff".to_string(), "b.com".to_string(), 50, 0)));
        assert!(out.contains(&("ff".to_string(), "(otros)".to_string(), 10, 0)));
        assert_eq!(out.len(), 3);
    }

    /// REGRESIÓN del crash-loop (2026-06-16): cuando el input YA trae una clave
    /// `(app, "(otros)")` —porque viene de una capa con top-N ya aplicado, p. ej.
    /// el rollup minuto→hora que lee `minute_app_remote`— `apply_top_n` debe
    /// FUNDIR esa cola preexistente en UNA sola fila `"(otros)"`, no reemitir una
    /// segunda. Antes emitía dos filas `"(otros)"` para la misma `(ts, app)` →
    /// `UNIQUE constraint failed` al insertar → el daemon moría en bucle.
    #[test]
    fn top_n_funde_otros_preexistente_sin_duplicar() {
        let mut acc: HashMap<(String, String), (u64, u64)> = HashMap::new();
        acc.insert(("ff".into(), "(otros)".into()), (1000, 100)); // cola ya plegada, grande
        acc.insert(("ff".into(), "a.com".into()), (100, 10));
        acc.insert(("ff".into(), "b.com".into()), (50, 5));
        acc.insert(("ff".into(), "c.com".into()), (10, 1));
        let out = apply_top_n(acc, 2);

        // Exactamente UNA fila "(otros)" para ff (antes había dos → choque de PK).
        let otros: Vec<_> = out.iter().filter(|(_, r, _, _)| r == "(otros)").collect();
        assert_eq!(out.iter().filter(|(a, _, _, _)| a == "ff").count(), 3); // a, b, (otros)
        assert_eq!(otros.len(), 1, "debe haber exactamente una fila (otros)");
        // El total se preserva: (otros) = preexistente(1000,100) + cola c.com(10,1).
        assert_eq!((otros[0].2, otros[0].3), (1010, 101));
        // Los top-2 reales se conservan intactos.
        assert!(out
            .iter()
            .any(|(_, r, rx, tx)| r == "a.com" && *rx == 100 && *tx == 10));
        assert!(out
            .iter()
            .any(|(_, r, rx, tx)| r == "b.com" && *rx == 50 && *tx == 5));

        // Sin claves (app, remote) duplicadas: la salida es insertable sin colisión.
        let mut keys: Vec<_> = out
            .iter()
            .map(|(a, r, _, _)| (a.clone(), r.clone()))
            .collect();
        let n = keys.len();
        keys.sort();
        keys.dedup();
        assert_eq!(
            keys.len(),
            n,
            "no debe haber claves (app, remote) duplicadas"
        );
    }

    /// `apply_top_n` debe ser idempotente: reaplicarla sobre su propia salida no
    /// cambia nada (mismos totales, una sola "(otros)"). Es la propiedad que
    /// garantiza que el rollup multinivel (minuto→hora→día) nunca duplique.
    #[test]
    fn top_n_es_idempotente_sobre_su_salida() {
        let mut acc: HashMap<(String, String), (u64, u64)> = HashMap::new();
        for i in 0..5 {
            acc.insert(("ff".into(), format!("h{i}.com")), (100 - i as u64, 0));
        }
        let primera = apply_top_n(acc, 2);
        let mut segunda_in: HashMap<(String, String), (u64, u64)> = HashMap::new();
        for (app, remote, rx, tx) in &primera {
            segunda_in.insert((app.clone(), remote.clone()), (*rx, *tx));
        }
        let mut segunda = apply_top_n(segunda_in, 2);
        let mut esperado = primera.clone();
        segunda.sort();
        esperado.sort();
        assert_eq!(segunda, esperado);
    }

    #[test]
    fn abre_con_wal_y_esquema() {
        let conn = mem();
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN
                 ('minute_iface','hour_iface','day_iface','meta')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 4);
    }

    #[test]
    fn open_or_recover_respalda_base_corrupta() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("caudal.db");
        std::fs::write(&db, b"esto no es una base sqlite valida___").unwrap();
        let conn = open_or_recover(&db).unwrap();
        conn.execute("INSERT INTO minute_iface VALUES (0,'x',1,1)", [])
            .unwrap();
        assert_eq!(apartadas(dir.path()).len(), 1);
    }

    #[test]
    fn open_or_recover_no_respalda_por_error_de_permisos() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("caudal.db");
        {
            // Crear base sana en journal_mode=DELETE (sin WAL) para que
            // el pragma_update("journal_mode","WAL") falle en readonly.
            // open() activa WAL, por lo que usamos Connection::open directo.
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS minute_iface (
                    ts INTEGER NOT NULL, iface TEXT NOT NULL,
                    rx INTEGER NOT NULL, tx INTEGER NOT NULL,
                    PRIMARY KEY (ts, iface)
                ) WITHOUT ROWID;",
            )
            .unwrap();
            conn.execute("INSERT INTO minute_iface VALUES (0,'x',1,1)", [])
                .unwrap();
        }
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o444)).unwrap();
        let res = open_or_recover(&db);
        assert!(
            res.is_err(),
            "error de permisos debe propagarse, no recuperarse"
        );
        assert!(
            apartadas(dir.path()).is_empty(),
            "la base sana no debe moverse"
        );
        // restaurar permisos para que tempdir pueda limpiar
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn esquema_incluye_tablas_app() {
        let conn = mem();
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN
                 ('minute_app','hour_app','day_app')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 3);
    }

    /// Bases apartadas en una carpeta.
    fn apartadas(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.contains(".corrupt-"))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn una_base_danada_se_aparta_entera() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("caudal.db");
        std::fs::write(&db, b"basura").unwrap();
        std::fs::write(dir.path().join("caudal.db-wal"), b"basura").unwrap();
        let conn = reemplazar(&db, "prueba").unwrap();
        guardar(&conn, &[minuto(60)]);
        let v = apartadas(dir.path());
        // Con su registro de cambios al lado, SQLite puede recuperarla.
        assert_eq!(v.len(), 2, "{v:?}");
        assert_eq!(format!("{}-wal", v[0]), v[1]);
        assert_eq!(std::fs::read(dir.path().join(&v[0])).unwrap(), b"basura");
    }

    #[test]
    fn un_minuto_se_guarda_entero_o_no_se_guarda() {
        let conn = mem();
        let clases = BTreeMap::from([("eth0".to_string(), Clase::Fisica)]);
        let m = [Arc::new(minuto(60))];
        drop(preparar(&conn, &m, &clases).unwrap()); // sin confirmar
        for t in ["minute_iface", "minute_app", "minute_app_remote"] {
            assert_eq!(suma(&conn, t).0, 0, "{t}");
        }
        assert_eq!(leer_clases(&conn).unwrap(), Clases::default());
        preparar(&conn, &m, &clases).unwrap().commit().unwrap();
        for t in ["minute_iface", "minute_app", "minute_app_remote"] {
            assert_eq!(suma(&conn, t).0, 1, "{t}");
        }
        assert_eq!(leer_clases(&conn).unwrap().de("eth0"), Clase::Fisica);
        // El mismo minuto otra vez (el daemon se reinició a mitad): se suma.
        guardar(&conn, &[minuto(60)]);
        assert_eq!(suma(&conn, "minute_iface"), (1, 200, 20));
        assert_eq!(suma(&conn, "minute_app"), (1, 80, 8));
        assert_eq!(suma(&conn, "minute_app_remote"), (1, 80, 8));
    }

    #[test]
    fn un_minuto_que_llega_tarde_entra_tambien_en_su_hora_y_su_dia() {
        let conn = mem();
        guardar_marcas_de_prueba(&conn, DIA + 5 * HORA);
        // Uno por hora: ya agregados hora y día; solo la hora; ninguno.
        guardar(
            &conn,
            &[minuto(DIA - 60), minuto(DIA + 60), minuto(DIA + 5 * HORA)],
        );
        for (familia, bytes) in [
            ("iface", (100, 10)),
            ("app", (40, 4)),
            ("app_remote", (40, 4)),
        ] {
            for (capa, veces) in [("minute", 3), ("hour", 2), ("day", 1)] {
                let tabla = format!("{capa}_{familia}");
                let esperado = (veces, veces * bytes.0, veces * bytes.1);
                assert_eq!(suma(&conn, &tabla), esperado, "{tabla}");
            }
        }
    }

    #[test]
    fn sumar_hosts_tarde_no_pasa_del_tope_ni_pierde_bytes() {
        let conn = mem();
        meta_set(&conn, REMOTE_CAPAS.marca_hora, HORA).unwrap();
        for i in 0..4 {
            let hosts = (0..40).map(|h| ("ff".into(), format!("m{i}h{h}.com"), 1 + h, 1));
            guardar(
                &conn,
                &[Minuto {
                    ts: i * 60,
                    hosts: hosts.collect(),
                    ..Default::default()
                }],
            );
        }
        let (filas, rx, tx) = suma(&conn, "hour_app_remote");
        assert_eq!(filas as usize, HOSTS_POR_APP + 1);
        assert_eq!((rx, tx), (4 * (40 * 41 / 2), 4 * 40));
    }
}
