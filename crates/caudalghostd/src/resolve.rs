//! Nombres de host: qué dominio pidió la app para llegar a cada IP, según las respuestas DNS
//! que publica systemd-resolved. Se mira al vuelo; nunca se pregunta a la red (reverse-DNS).
//! Sin resolved, o sin permiso para escucharlo, se muestran las IP.

use std::collections::HashMap;
use std::io::{Error, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

const MONITOR_SOCKET: &str = "/run/systemd/resolve/io.systemd.Resolve.Monitor";
/// TTL de las entradas de caché. El monitor no entrega TTL por respuesta; usamos
/// uno fijo prudente — las apps re-resuelven y refrescan. Footprint acotado.
const CACHE_TTL_SECS: i64 = 600;
const CACHE_CAP: usize = 8_192;
/// Longitud máxima de un FQDN (RFC 1035). Un hostname del monitor más largo (o
/// con caracteres de control) es ilegítimo: se descarta antes de cachearlo y
/// pintarlo, para no inflar la caché ni inyectar control en la UI.
const MAX_HOSTNAME_LEN: usize = 253;
/// Tope defensivo del buffer de recepción del monitor varlink: si llega ese
/// volumen sin un delimitador NUL, se corta la conexión (evita crecimiento de
/// memoria sin límite en el daemon).
const MAX_MONITOR_BUF: usize = 1024 * 1024;
/// Espera máxima entre dos intentos de conexión con el monitor.
const ESPERA_MAX: Duration = Duration::from_secs(60);
/// Y si lo que falta es permiso: no va a cambiar solo, y cada intento despierta a polkit.
const ESPERA_SIN_PERMISO: Duration = Duration::from_secs(600);

/// ¿Es un hostname aceptable para cachear? No vacío, ≤253 chars y sin controles.
fn is_acceptable_hostname(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_HOSTNAME_LEN && !name.chars().any(|c| c.is_control())
}

/// Caché IP→(nombre, caducidad en `segundos`). Tope simple por inserción: al exceder `cap`
/// se limpia la mitad más antigua por expiry (evita crecimiento ilimitado).
pub struct HostCache {
    map: HashMap<IpAddr, (String, i64)>,
    cap: usize,
}

impl HostCache {
    pub fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            cap: cap.max(1),
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Nombre vigente para `ip` si su expiry es estrictamente posterior a `now`.
    pub fn lookup(&self, ip: IpAddr, now: i64) -> Option<String> {
        self.map
            .get(&ip)
            .filter(|(_, exp)| *exp > now)
            .map(|(name, _)| name.clone())
    }

    /// Inserta/actualiza; si excede el tope, poda la mitad de menor expiry.
    pub fn insert(&mut self, ip: IpAddr, name: String, expiry: i64) {
        if self.map.len() >= self.cap && !self.map.contains_key(&ip) {
            let mut entries: Vec<(IpAddr, i64)> =
                self.map.iter().map(|(k, (_, e))| (*k, *e)).collect();
            entries.sort_by_key(|(_, e)| *e);
            for (k, _) in entries.into_iter().take(self.map.len() / 2 + 1) {
                self.map.remove(&k);
            }
        }
        self.map.insert(ip, (name, expiry));
    }
}

/// Segundos de un reloj que no salta: corregir la hora del equipo no hace caducar los
/// nombres ni los eterniza.
pub fn segundos() -> i64 {
    static INICIO: LazyLock<Instant> = LazyLock::new(Instant::now);
    INICIO.elapsed().as_secs() as i64
}

/// Nombre de cada conversación (proceso + IP), fijo mientras siga activa.
///
/// Una misma IP sirve a muchos sitios (una CDN). Si el nombre se buscara en cada lectura, una
/// descarga cambiaría de host cuando OTRA app abre otro sitio en esa IP, y lo perdería al
/// caducar el DNS aunque siguiera bajando.
#[derive(Default)]
pub struct Nombres {
    /// (proceso, IP) → (nombre, última actividad)
    fijos: HashMap<(u32, IpAddr), (String, i64)>,
}

impl Nombres {
    /// Nombre de `ip` para el proceso `tgid`. `buscar` da el último que alguien pidió por DNS.
    pub fn de(
        &mut self,
        tgid: u32,
        ip: IpAddr,
        ahora: i64,
        buscar: impl FnOnce(IpAddr) -> Option<String>,
    ) -> Option<String> {
        if let Some((nombre, visto)) = self.fijos.get_mut(&(tgid, ip)) {
            // Tras una pausa larga puede ser otra conversación: manda lo que se haya pedido
            // desde entonces. Si nadie pidió nada, es la misma de antes.
            if ahora - *visto > CACHE_TTL_SECS {
                if let Some(nuevo) = buscar(ip) {
                    *nombre = nuevo;
                }
            }
            *visto = ahora;
            return Some(nombre.clone());
        }
        let nombre = buscar(ip)?;
        if self.fijos.len() >= CACHE_CAP {
            let mut vistos: Vec<i64> = self.fijos.values().map(|(_, v)| *v).collect();
            let mitad = vistos.len() / 2;
            let corte = *vistos.select_nth_unstable(mitad).1;
            self.fijos.retain(|_, (_, visto)| *visto > corte);
        }
        self.fijos.insert((tgid, ip), (nombre.clone(), ahora));
        Some(nombre)
    }
}

/// Extrae pares (IP, hostname) de los `parameters` de un mensaje del monitor.
/// Solo registros A (1) y AAAA (28); PTR y demás se ignoran (jamás reverse-DNS).
/// Atribuye cada IP al nombre de la pregunta (lo que la app pidió), o al nombre
/// del propio registro si no hay pregunta. Tolerante: omite lo que no encaje.
pub fn parse_monitor_answer(params: &serde_json::Value) -> Vec<(IpAddr, String)> {
    // Sin el punto final y en minúsculas: DNS no las distingue, y `Ejemplo.COM` saldría
    // en las listas como un host distinto de `ejemplo.com`.
    fn strip_dot(s: &str) -> String {
        s.strip_suffix('.').unwrap_or(s).to_ascii_lowercase()
    }
    let q_name = params
        .get("question")
        .and_then(|q| q.get(0))
        .and_then(|k| k.get("name"))
        .and_then(|n| n.as_str())
        .map(strip_dot);

    let mut out = Vec::new();
    let Some(answers) = params.get("answer").and_then(|a| a.as_array()) else {
        return out;
    };
    for ans in answers {
        let Some(rr) = ans.get("rr") else { continue };
        let key = rr.get("key");
        let Some(rtype) = key.and_then(|k| k.get("type")).and_then(|t| t.as_i64()) else {
            continue;
        };
        let Some(addr) = rr.get("address").and_then(|a| a.as_array()) else {
            continue;
        };
        let bytes: Vec<u8> = addr
            .iter()
            .filter_map(|n| n.as_u64())
            .map(|n| n as u8)
            .collect();
        let ip = match rtype {
            1 if bytes.len() == 4 => {
                IpAddr::V4(Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]))
            }
            28 if bytes.len() == 16 => {
                let mut o = [0u8; 16];
                o.copy_from_slice(&bytes);
                IpAddr::V6(Ipv6Addr::from(o))
            }
            _ => continue, // PTR, CNAME, longitud inválida, etc.
        };
        let name = q_name.clone().unwrap_or_else(|| {
            key.and_then(|k| k.get("name"))
                .and_then(|n| n.as_str())
                .map(strip_dot)
                .unwrap_or_default()
        });
        if is_acceptable_hostname(&name) {
            out.push((ip, name));
        }
    }
    out
}

/// Nombres que systemd-resolved va publicando, recogidos por un hilo propio.
pub struct ResolvedResolver {
    cache: Arc<Mutex<HostCache>>,
}

impl ResolvedResolver {
    /// Lanza el hilo que escucha al monitor. Mientras no pueda, la caché está vacía y se ven
    /// las IP.
    pub fn start() -> Self {
        let cache = Arc::new(Mutex::new(HostCache::new(CACHE_CAP)));
        let suya = cache.clone();
        std::thread::spawn(move || {
            vigilar(
                &suya,
                || UnixStream::connect(MONITOR_SOCKET),
                |t| {
                    std::thread::sleep(t);
                    true
                },
                |aviso| eprintln!("caudalghostd: {aviso}"),
            )
        });
        Self { cache }
    }

    /// Último nombre pedido para `ip`, si no ha caducado.
    pub fn lookup(&self, ip: IpAddr) -> Option<String> {
        self.cache.lock().ok()?.lookup(ip, segundos())
    }
}

/// Mantiene la escucha: si se corta (resolved se reinicia al actualizar el sistema), vuelve a
/// conectar, cada vez con más calma mientras falle. Avisa solo cuando cambia el estado.
/// `dormir` devuelve `false` para terminar (solo en las pruebas).
fn vigilar(
    cache: &Mutex<HostCache>,
    mut conectar: impl FnMut() -> std::io::Result<UnixStream>,
    mut dormir: impl FnMut(Duration) -> bool,
    mut avisar: impl FnMut(&str),
) {
    let mut espera = Duration::from_secs(1);
    let mut activo = None;
    loop {
        let desde = Instant::now();
        let mut valida = false;
        let motivo = match conectar() {
            Err(e) => e,
            Ok(conexion) => escuchar(conexion, cache, || {
                valida = true;
                if activo != Some(true) {
                    avisar("nombres de host activos (systemd-resolved)");
                    activo = Some(true);
                }
            }),
        };
        let negado = motivo.kind() == ErrorKind::PermissionDenied;
        if activo != Some(false) {
            avisar(&if negado {
                format!("sin permiso para leer los nombres de host ({motivo}): se verán las IP")
            } else {
                format!("sin nombres de host ({motivo}): se verán las IP; sigo intentándolo")
            });
            activo = Some(false);
        }
        if valida || desde.elapsed() >= ESPERA_MAX {
            espera = Duration::from_secs(1);
        }
        if !dormir(espera) {
            return;
        }
        espera = (espera * 2).min(if negado {
            ESPERA_SIN_PERMISO
        } else {
            ESPERA_MAX
        });
    }
}

/// Se suscribe al monitor y guarda cada respuesta hasta que la conexión se acaba; devuelve
/// por qué. `valida` se llama con cada mensaje aceptado.
fn escuchar(mut stream: UnixStream, cache: &Mutex<HostCache>, mut valida: impl FnMut()) -> Error {
    let suscripcion = b"{\"method\":\"io.systemd.Resolve.Monitor.SubscribeQueryResults\",\
        \"parameters\":{},\"more\":true}\0";
    if let Err(e) = stream.write_all(suscripcion) {
        return e;
    }
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut chunk = [0u8; 4096];
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) => return Error::other("systemd-resolved cerró la conexión"),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return e,
        };
        buf.extend_from_slice(&chunk[..n]);
        // Mensajes varlink: JSON terminados en NUL.
        while let Some(pos) = buf.iter().position(|&b| b == 0) {
            let msg: Vec<u8> = buf.drain(..=pos).collect();
            let json = &msg[..msg.len() - 1]; // sin el NUL
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(json) else {
                continue;
            };
            if let Some(err) = val.get("error").and_then(|e| e.as_str()) {
                // `org.varlink.service.PermissionDenied`,
                // `io.systemd.InteractiveAuthenticationRequired`…
                let negado = err.contains("Permission") || err.contains("Authentication");
                let clase = if negado {
                    ErrorKind::PermissionDenied
                } else {
                    ErrorKind::Other
                };
                return Error::new(clase, err.to_string());
            }
            let Some(params) = val.get("parameters") else {
                continue;
            };
            valida();
            let exp = segundos() + CACHE_TTL_SECS;
            if let Ok(mut c) = cache.lock() {
                for (ip, name) in parse_monitor_answer(params) {
                    c.insert(ip, name, exp);
                }
            }
        }
        if buf.len() > MAX_MONITOR_BUF {
            return Error::other(format!("mensaje de más de {MAX_MONITOR_BUF} bytes"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(a: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, a, a, a))
    }

    #[test]
    fn cache_respeta_expiry() {
        let mut c = HostCache::new(8);
        c.insert(ip(1), "a.com".into(), 100);
        assert_eq!(c.lookup(ip(1), 50), Some("a.com".to_string())); // vivo
        assert_eq!(c.lookup(ip(1), 100), None); // expirado (expiry no es > now)
        assert_eq!(c.lookup(ip(2), 50), None); // ausente
    }

    #[test]
    fn cache_evita_crecer_sin_limite() {
        let mut c = HostCache::new(2);
        c.insert(ip(1), "a".into(), 1000);
        c.insert(ip(2), "b".into(), 1000);
        c.insert(ip(3), "c".into(), 1000); // excede cap 2 → evicción
        assert!(c.len() <= 2);
        assert_eq!(c.lookup(ip(3), 0), Some("c".to_string())); // el más nuevo queda
    }

    #[test]
    fn el_nombre_de_una_conversacion_no_cambia_mientras_sigue_activa() {
        let (mut n, navegador, descargas) = (Nombres::default(), 10, 20);
        let pone = |s: &'static str| move |_: IpAddr| Some(s.to_string());
        assert_eq!(
            n.de(descargas, ip(1), 0, pone("a.com")).as_deref(),
            Some("a.com")
        );
        // Otra app abre otro sitio que vive en la misma IP (una CDN): cada una, el suyo.
        assert_eq!(
            n.de(navegador, ip(1), 2, pone("b.com")).as_deref(),
            Some("b.com")
        );
        assert_eq!(
            n.de(descargas, ip(1), 4, pone("b.com")).as_deref(),
            Some("a.com")
        );
        // Una hora descargando, con el DNS ya caducado: conserva el nombre.
        for t in (4..3_600).step_by(300) {
            assert_eq!(
                n.de(descargas, ip(1), t, |_| None).as_deref(),
                Some("a.com")
            );
        }
    }

    #[test]
    fn tras_una_pausa_larga_manda_lo_ultimo_que_se_pidio() {
        let mut n = Nombres::default();
        let pone = |s: &'static str| move |_: IpAddr| Some(s.to_string());
        n.de(1, ip(1), 0, pone("a.com"));
        // Una sesión SSH callada una hora: nadie ha vuelto a preguntar, sigue siendo ella.
        assert_eq!(n.de(1, ip(1), 3_600, |_| None).as_deref(), Some("a.com"));
        // Días después, el mismo navegador abre otro sitio en esa IP.
        assert_eq!(
            n.de(1, ip(1), 200_000, pone("b.com")).as_deref(),
            Some("b.com")
        );
    }

    #[test]
    fn sin_nombre_no_se_fija_nada() {
        let mut n = Nombres::default();
        assert_eq!(n.de(1, ip(1), 0, |_| None), None);
        // La respuesta del DNS llegó un instante después que los primeros bytes.
        assert_eq!(
            n.de(1, ip(1), 2, |_| Some("a.com".into())).as_deref(),
            Some("a.com")
        );
    }

    #[test]
    fn los_nombres_fijados_tampoco_crecen_sin_limite() {
        let mut n = Nombres::default();
        for i in 0..(CACHE_CAP as u32 * 2) {
            n.de(i, ip(1), i as i64, |_| Some("a.com".into()));
        }
        assert!(n.fijos.len() <= CACHE_CAP);
        let ultimo = CACHE_CAP as u32 * 2 - 1;
        assert!(
            n.fijos.contains_key(&(ultimo, ip(1))),
            "se olvida lo más viejo"
        );
    }

    /// Un mensaje del monitor: `ip(a)` se llama `nombre`.
    fn respuesta(a: u8, nombre: &str) -> Vec<u8> {
        let mut m = format!(
            r#"{{"parameters":{{"question":[{{"name":"{nombre}"}}],
                "answer":[{{"rr":{{"key":{{"type":1}},"address":[{a},{a},{a},{a}]}}}}]}}}}"#
        )
        .into_bytes();
        m.push(0);
        m
    }

    /// Resolved de mentira: cada conexión manda lo suyo y se cierra.
    fn conexion(mensajes: &[Vec<u8>]) -> UnixStream {
        let (nuestro, suyo) = UnixStream::pair().unwrap();
        for m in mensajes {
            (&suyo).write_all(m).unwrap();
        }
        suyo.shutdown(std::net::Shutdown::Write).unwrap();
        // El otro extremo sigue abierto para que la suscripción no falle.
        std::mem::forget(suyo);
        nuestro
    }

    #[test]
    fn si_resolved_se_reinicia_se_vuelve_a_conectar() {
        let cache = Mutex::new(HostCache::new(8));
        // La primera conexión se corta a media respuesta: ese trozo no debe ensuciar la
        // siguiente.
        let mut a_medias = respuesta(1, "a.com");
        a_medias.extend(&respuesta(9, "roto.com")[..30]);
        let mut conexiones = vec![
            Ok(conexion(&[a_medias])),
            Err(std::io::ErrorKind::NotFound.into()),
            Err(std::io::ErrorKind::NotFound.into()),
            Ok(conexion(&[respuesta(2, "b.com")])),
        ]
        .into_iter();
        let mut esperas = vec![];
        let mut avisos = vec![];
        vigilar(
            &cache,
            || conexiones.next().unwrap(),
            |t| {
                esperas.push(t.as_secs());
                esperas.len() < 4
            },
            |a| avisos.push(a.to_string()),
        );
        let c = cache.lock().unwrap();
        let t = segundos();
        assert_eq!(c.lookup(ip(1), t).as_deref(), Some("a.com"));
        assert_eq!(c.lookup(ip(2), t).as_deref(), Some("b.com"));
        assert_eq!(c.lookup(ip(9), t), None);
        // Si falla seguido se espera cada vez más; tras una conexión buena, se empieza de cero.
        assert_eq!(esperas, [1, 2, 4, 1]);
        // Se avisa al cambiar de estado, no en cada intento.
        assert_eq!(avisos.len(), 4, "{avisos:#?}");
        assert!(avisos[0].contains("activos") && avisos[2].contains("activos"));
        assert!(avisos[1].contains("IP") && avisos[3].contains("IP"));
    }

    #[test]
    fn sin_permiso_se_insiste_poco_y_se_dice_una_vez() {
        let cache = Mutex::new(HostCache::new(8));
        let negado = br#"{"error":"io.systemd.InteractiveAuthenticationRequired"}"#;
        let mut negado = negado.to_vec();
        negado.push(0);
        let (mut n, mut esperas, mut avisos) = (0, vec![], vec![]);
        vigilar(
            &cache,
            || {
                n += 1;
                match n % 2 {
                    0 => Err(std::io::ErrorKind::PermissionDenied.into()),
                    _ => Ok(conexion(std::slice::from_ref(&negado))),
                }
            },
            |t| {
                esperas.push(t.as_secs());
                esperas.len() < 12
            },
            |a| avisos.push(a.to_string()),
        );
        assert_eq!(&esperas[..4], [1, 2, 4, 8]);
        assert_eq!(esperas.last(), Some(&ESPERA_SIN_PERMISO.as_secs()));
        assert_eq!(avisos.len(), 1, "{avisos:#?}");
        assert!(avisos[0].contains("permiso"), "{avisos:#?}");
    }

    #[test]
    fn el_mismo_sitio_con_otras_mayusculas_no_es_otro_host() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"question":[{"class":1,"type":1,"name":"WWW.Ejemplo.COM."}],
                "answer":[{"rr":{"key":{"class":1,"type":1,"name":"x"},"address":[1,2,3,4]}}]}"#,
        )
        .unwrap();
        assert_eq!(parse_monitor_answer(&v)[0].1, "www.ejemplo.com");
    }

    #[test]
    fn parsea_a_y_aaaa_usando_el_nombre_de_la_pregunta() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{
          "state":"success",
          "question":[{"class":1,"type":1,"name":"example.com"}],
          "answer":[
            {"rr":{"key":{"class":1,"type":1,"name":"example.com."},"address":[93,184,215,14]},"raw":"x"},
            {"rr":{"key":{"class":1,"type":28,"name":"example.com."},"address":[38,6,40,0,0,0,0,0,0,0,0,0,0,0,0,1]},"raw":"y"},
            {"rr":{"key":{"class":1,"type":12,"name":"14.215.184.93.in-addr.arpa"},"address":null},"raw":"z"}
          ]
        }"#,
        )
        .unwrap();
        let mut out = parse_monitor_answer(&v);
        out.sort_by_key(|p| p.0);
        // El PTR (type 12) se ignora; A y AAAA quedan, atribuidos al nombre de la pregunta.
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|(_, name)| name == "example.com"));
        assert!(out.iter().any(|(ip, _)| ip.to_string() == "93.184.215.14"));
        assert!(out.iter().any(|(ip, _)| ip.to_string() == "2606:2800::1"));
    }

    #[test]
    fn hostname_aceptable_rechaza_vacio_largo_y_control() {
        assert!(is_acceptable_hostname("example.com"));
        assert!(!is_acceptable_hostname(""));
        assert!(is_acceptable_hostname(&"a".repeat(MAX_HOSTNAME_LEN)));
        assert!(!is_acceptable_hostname(&"a".repeat(MAX_HOSTNAME_LEN + 1)));
        assert!(!is_acceptable_hostname("evil\nhost"));
        assert!(!is_acceptable_hostname("x\x1by"));
    }

    #[test]
    fn parse_descarta_hostname_larguisimo() {
        let largo = "a".repeat(10_000);
        let json = format!(
            r#"{{"question":[{{"class":1,"type":1,"name":"{largo}"}}],
                 "answer":[{{"rr":{{"key":{{"class":1,"type":1,"name":"{largo}."}},"address":[1,2,3,4]}},"raw":"x"}}]}}"#
        );
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(
            parse_monitor_answer(&v).is_empty(),
            "un hostname descomunal debe descartarse"
        );
    }

    #[test]
    fn parser_tolera_answer_vacio_o_ausente() {
        let v: serde_json::Value = serde_json::from_str(r#"{"ready":true}"#).unwrap();
        assert!(parse_monitor_answer(&v).is_empty());
        let v2: serde_json::Value =
            serde_json::from_str(r#"{"state":"success","answer":[]}"#).unwrap();
        assert!(parse_monitor_answer(&v2).is_empty());
    }

    /// `parse_monitor_answer` recibe JSON influido por la RED (respuestas DNS del
    /// monitor varlink de systemd-resolved). Frontera semi-no-confiable: ante un
    /// `Value` con estructura/tipos/longitudes inesperados NUNCA debe paniquear
    /// (índice fuera de rango en `address`, overflow, tipos cruzados). Red de
    /// regresión determinista; el fuzzing profundo vive en `fuzz/` (resolve_monitor).
    #[test]
    fn parse_monitor_answer_no_paniquea_con_json_adversarial() {
        let casos = [
            r#"null"#,
            r#"{}"#,
            r#"[]"#,
            r#"{"answer":"no-es-array"}"#,
            r#"{"answer":[null,1,"x",[]]}"#,
            r#"{"answer":[{"rr":null}]}"#,
            r#"{"answer":[{"rr":{"key":{"type":1},"address":[1,2,3]}}]}"#, // A con 3 bytes
            r#"{"answer":[{"rr":{"key":{"type":1},"address":[1,2,3,4,5,6]}}]}"#, // A con 6 bytes
            r#"{"answer":[{"rr":{"key":{"type":28},"address":[1,2,3,4]}}]}"#, // AAAA con 4 bytes
            r#"{"answer":[{"rr":{"key":{"type":1},"address":[999,-1,2,3]}}]}"#, // fuera de u8 / negativo
            r#"{"question":42,"answer":[{"rr":{"key":{"type":1,"name":"h."},"address":[8,8,8,8]}}]}"#,
            r#"{"answer":[{"rr":{"key":{"type":99999999999},"address":[]}}]}"#, // tipo enorme, addr vacío
        ];
        for c in casos {
            let v: serde_json::Value = serde_json::from_str(c).unwrap();
            let _ = parse_monitor_answer(&v); // no debe paniquear
        }
    }
}
