//! Lo que se VE: las cifras que imprime el binario real contra un daemon de mentira.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::{Command, Output, Stdio};

/// Corre `caudalghost <args>` en hora de Ecuador contra un daemon que responde
/// `respuesta`. Devuelve también la petición que recibió ese daemon.
fn correr(respuesta: &str, args: &[&str]) -> (String, Output) {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("fake.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let respuesta = format!("{respuesta}\n");
    let daemon = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut peticion = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut peticion)
            .unwrap();
        stream.write_all(respuesta.as_bytes()).unwrap();
        peticion
    });
    let out = Command::new(env!("CARGO_BIN_EXE_caudalghost"))
        .arg("--socket")
        .arg(&sock)
        .args(args)
        .env("TZ", "<-05>5")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    (daemon.join().unwrap(), out)
}

fn texto(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Celdas de la fila de la tabla que empieza por `nombre`.
fn fila(tabla: &str, nombre: &str) -> Vec<String> {
    tabla
        .lines()
        .map(|l| {
            l.trim_matches('│')
                .split('┆')
                .map(|c| c.trim().to_string())
                .collect::<Vec<_>>()
        })
        .find(|c| c[0] == nombre)
        .unwrap_or_else(|| panic!("no hay fila {nombre}:\n{tabla}"))
}

/// Una VPN (`corp0`) que viaja dentro del Wi-Fi, y tráfico interno.
const TOTAL: &str = r#"{"type":"total","rows":[
{"iface":"corp0","rx":100,"tx":10},{"iface":"lo","rx":40,"tx":40},{"iface":"wlp2s0","rx":105,"tx":11}],
"clases":{"corp0":"virtual","lo":"loopback","wlp2s0":"fisica"}}"#;

fn una_linea(json: &str) -> String {
    json.replace('\n', "")
}

#[test]
fn el_total_no_suma_la_vpn_ni_el_loopback() {
    let (_, out) = correr(&una_linea(TOTAL), &["total", "30d", "--all"]);
    let t = texto(&out);
    // Se listan las tres, pero la suma es solo lo que pasó por la red física.
    assert_eq!(fila(&t, "corp0")[1..4], ["100 B", "10 B", "110 B"]);
    assert_eq!(fila(&t, "lo")[1..4], ["40 B", "40 B", "80 B"]);
    assert_eq!(fila(&t, "Σ red")[1..4], ["105 B", "11 B", "116 B"]);
}

#[test]
fn el_loopback_solo_se_lista_con_all() {
    let (_, out) = correr(&una_linea(TOTAL), &["total", "30d"]);
    let t = texto(&out);
    assert!(!t.contains("│ lo "), "{t}");
    assert_eq!(fila(&t, "Σ red")[1..4], ["105 B", "11 B", "116 B"]);
}

#[test]
fn cada_interfaz_dice_su_clase_en_todos_los_formatos() {
    let (_, out) = correr(&una_linea(TOTAL), &["total", "30d", "--all"]);
    let t = texto(&out);
    assert_eq!(fila(&t, "wlp2s0")[4], "física");
    assert_eq!(fila(&t, "corp0")[4], "virtual");
    // En CSV y JSON, sin tilde y al final: un script que lea por posición no se rompe.
    let (_, out) = correr(&una_linea(TOTAL), &["total", "30d", "--all", "-o", "csv"]);
    assert_eq!(
        texto(&out).trim_end(),
        "interfaz,rx,tx,total,clase\n\
         wlp2s0,105 B,11 B,116 B,fisica\n\
         corp0,100 B,10 B,110 B,virtual\n\
         lo,40 B,40 B,80 B,loopback",
        "y las físicas van primero"
    );
    let (_, out) = correr(&una_linea(TOTAL), &["total", "30d", "-o", "ndjson"]);
    let v: serde_json::Value = serde_json::from_str(texto(&out).lines().next().unwrap()).unwrap();
    assert_eq!(
        v,
        serde_json::json!({"iface":"wlp2s0","rx":105,"tx":11,"clase":"fisica"})
    );
    let (_, out) = correr(
        &una_linea(TOTAL),
        &["total", "30d", "-o", "ndjson", "--fields", "interfaz,clase"],
    );
    let v: serde_json::Value = serde_json::from_str(texto(&out).lines().next().unwrap()).unwrap();
    assert_eq!(v, serde_json::json!({"interfaz":"wlp2s0","clase":"fisica"}));
}

#[test]
fn now_tambien_dice_la_clase_en_formato_de_maquina() {
    let snap = r#"{"type":"snapshot","samples":[{"ts":0,"deltas":[{"iface":"corp0","rx":9,"tx":0},{"iface":"wlp2s0","rx":10,"tx":0}],"apps":[],"flows":[]}],"clases":{"corp0":"virtual","wlp2s0":"fisica"}}"#;
    let (_, out) = correr(snap, &["now", "-o", "csv"]);
    assert_eq!(
        texto(&out).trim_end(),
        "interfaz,rx,tx,total,clase\nwlp2s0,10 B,0 B,10 B,fisica\ncorp0,9 B,0 B,9 B,virtual"
    );
}

#[test]
fn now_divide_entre_los_segundos_que_pasaron() {
    // Un daemon que muestrea cada 5 s: 3 muestras de 5 000 B son 1 000 B/s, no 5 000.
    let m = |ts: i64| format!(r#"{{"ts":{ts},"deltas":[{{"iface":"eth0","rx":5000,"tx":0}}]}}"#);
    let snap = format!(
        r#"{{"type":"snapshot","samples":[{},{},{}]}}"#,
        m(100),
        m(105),
        m(110)
    );
    let (_, out) = correr(&snap, &["now", "-u", "decimal"]);
    assert_eq!(fila(&texto(&out), "eth0")[1], "1.0 KB/s");
    assert!(texto(&out).contains("últimos 15 s"), "{}", texto(&out));
}

#[test]
fn la_serie_por_dias_pone_cada_dato_en_su_dia_local() {
    // 12-dic 20:00 en Ecuador: en UTC ya es 13-dic, y antes salía con fecha del 12 lo
    // que era del 13.
    let puntos = r#"{"type":"series","points":[{"ts":1797123600,"rx":5,"tx":1},{"ts":1797166800,"rx":9,"tx":2}]}"#;
    let (peticion, out) = correr(puntos, &["serie", "30d", "-o", "csv"]);
    assert!(peticion.contains(r#""bucket":"hour""#), "{peticion}");
    assert_eq!(
        texto(&out).trim_end(),
        "tiempo,rx,tx,total\n2026-12-12,5 B,1 B,6 B\n2026-12-13,9 B,2 B,11 B"
    );
}

#[test]
fn los_hosts_de_hace_mas_de_90_dias_avisan_que_son_aproximados() {
    let hosts = r#"{"type":"top_remotes","rows":[{"host":"ejemplo.com","rx":5,"tx":1}]}"#;
    let (_, out) = correr(hosts, &["hosts", "dia:2026-01-15"]);
    assert!(texto(&out).contains("aproximado"), "{}", texto(&out));
    let (_, out) = correr(hosts, &["hosts", "7d"]);
    assert!(!texto(&out).contains("aproximado"), "{}", texto(&out));
}

#[test]
fn una_tuberia_cerrada_termina_en_silencio() {
    // `caudalghost … | head -1`: el lector se va antes. No es un fallo nuestro.
    let mut hijo = Command::new(env!("CARGO_BIN_EXE_caudalghost"))
        .args(["completions", "bash"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(hijo.stdout.take()); // nadie lee
    let out = hijo.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert_eq!(out.status.code(), Some(0));
}
