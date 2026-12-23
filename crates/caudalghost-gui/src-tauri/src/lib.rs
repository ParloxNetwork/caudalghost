mod ipc;

use caudalghost_core::proto::{Request, Response};
use caudalghost_core::types::Sample;
use serde::Serialize;
use tauri::Emitter;

#[derive(Clone, Serialize)]
struct LiveUpdate {
    connected: bool,
    ebpf: bool,
    version: String,
    samples: Vec<Sample>,
    /// Segundos que abarcan `samples`: para mostrar sus totales como tasa.
    secs: u64,
    /// Interfaces que cuentan en el total (gráfica y tasa); el resto solo se lista.
    suman: Vec<String>,
    iface_ips: std::collections::HashMap<String, String>,
    /// Por qué no conecta cuando `connected == false` (caído / sin permiso / otro).
    /// `Ok` cuando sí conecta. Permite a la GUI ofrecer la acción correcta.
    reason: ipc::ConnReason,
}

/// Una pasada de sondeo del daemon: ping + snapshot. Fuente única de verdad para
/// el loop en vivo y para el botón "Reintentar" (comando `reconnect`).
fn poll() -> LiveUpdate {
    let pong = ipc::call(&Request::Ping);
    let snap = ipc::call(&Request::Snapshot { seconds: 60 });
    match (pong, snap) {
        (Ok(Response::Pong { version, ebpf }), Ok(Response::Snapshot { samples, clases })) => {
            let vistas = samples.iter().flat_map(|s| &s.deltas);
            LiveUpdate {
                connected: true,
                ebpf,
                version,
                suman: clases
                    .cuentan(vistas.map(|d| d.iface.as_str()))
                    .into_iter()
                    .collect(),
                secs: caudalghost_core::types::segundos(&samples),
                samples,
                iface_ips: iface_ips(),
                reason: ipc::ConnReason::Ok,
            }
        }
        _ => {
            // No respondió: clasifica el porqué. Si el socket conecta pero no
            // contesta (daemon a medio arrancar), es "otro", no "caído".
            let reason = match ipc::probe_reason() {
                ipc::ConnReason::Ok => ipc::ConnReason::Other,
                r => r,
            };
            LiveUpdate {
                connected: false,
                ebpf: false,
                version: String::new(),
                samples: vec![],
                secs: 1,
                suman: vec![],
                iface_ips: Default::default(),
                reason,
            }
        }
    }
}

/// Reintento inmediato disparado por el usuario desde la GUI (botón "Reintentar").
#[tauri::command]
fn reconnect() -> LiveUpdate {
    poll()
}

fn iface_ips() -> std::collections::HashMap<String, String> {
    let mut m = std::collections::HashMap::new();
    if let Ok(addrs) = if_addrs::get_if_addrs() {
        for a in addrs {
            if let std::net::IpAddr::V4(v4) = a.addr.ip() {
                if !v4.is_loopback() {
                    m.entry(a.name).or_insert_with(|| v4.to_string());
                }
            }
        }
    }
    m
}

#[tauri::command]
fn ping() -> Result<Response, String> {
    ipc::call(&Request::Ping)
}

#[tauri::command]
fn snapshot(seconds: u32) -> Result<Response, String> {
    ipc::call(&Request::Snapshot { seconds })
}

#[derive(Debug, PartialEq, serde::Serialize)]
struct Caudal {
    rx: u64,
    tx: u64,
}

#[derive(serde::Serialize)]
struct HistoryData {
    series: Vec<caudalghost_core::proto::SeriePoint>,
    /// Una fila por interfaz; las que cuentan en el total están en `suman`.
    total: Vec<caudalghost_core::proto::TotalRow>,
    suman: Vec<String>,
    /// Total de red del rango: el del encabezado, igual a la suma de la gráfica.
    red: Caudal,
    /// De más de 90 días solo queda el total de cada día UTC por host.
    hosts_aprox: bool,
    apps: Vec<caudalghost_core::proto::AppRow>,
    hosts: Vec<caudalghost_core::proto::RemoteRow>,
    start: i64,
    end: i64,
}

#[tauri::command]
fn history(rango: String) -> Result<HistoryData, String> {
    let ahora = jiff::ZonedDateTime::now();
    let (start, end, bucket) = ipc::history_window(&rango, &ahora).map_err(|e| e.to_string())?;
    let series = match ipc::serie(start, end, bucket, &ahora)? {
        Response::Series { points } => points,
        Response::Error { message } => return Err(message),
        _ => return Err("respuesta inesperada (series)".into()),
    };
    let (total, clases) = match ipc::call(&Request::Total { start, end })? {
        Response::Total { rows, clases } => (rows, clases),
        Response::Error { message } => return Err(message),
        _ => return Err("respuesta inesperada (total)".into()),
    };
    let apps = match ipc::call(&Request::TotalApps { start, end })? {
        Response::TotalApps { rows } => rows,
        Response::Error { message } => return Err(message),
        _ => return Err("respuesta inesperada (apps)".into()),
    };
    let hosts = match ipc::call(&Request::TopRemotes {
        start,
        end,
        app: None,
    })? {
        Response::TopRemotes { rows } => rows,
        Response::Error { message } => return Err(message),
        _ => return Err("respuesta inesperada (hosts)".into()),
    };
    let (suman, red) = total_de_red(&total, &clases);
    let detalle_hosts = caudalghost_core::retention::REMOTE_HOUR_RETENTION_SECS;
    Ok(HistoryData {
        series,
        total,
        suman,
        red,
        hosts_aprox: start < ahora.timestamp().as_second() - detalle_hosts,
        apps,
        hosts,
        start,
        end,
    })
}

/// Qué interfaces cuentan y cuánto suman (regla de `caudalghost_core::iface`).
fn total_de_red(
    filas: &[caudalghost_core::proto::TotalRow],
    clases: &caudalghost_core::iface::Clases,
) -> (Vec<String>, Caudal) {
    let suman = clases.cuentan(filas.iter().map(|f| f.iface.as_str()));
    let (rx, tx) = clases.total(filas);
    (suman.into_iter().collect(), Caudal { rx, tx })
}

/// Top de hosts de un rango, filtrable por app (drilldown). app vacío → global.
#[tauri::command]
fn top_remotes(
    rango: String,
    app: Option<String>,
) -> Result<Vec<caudalghost_core::proto::RemoteRow>, String> {
    let (start, end, _bucket) =
        ipc::history_window(&rango, &jiff::ZonedDateTime::now()).map_err(|e| e.to_string())?;
    match ipc::call(&Request::TopRemotes { start, end, app })? {
        Response::TopRemotes { rows } => Ok(rows),
        Response::Error { message } => Err(message),
        _ => Err("respuesta inesperada (top_remotes)".into()),
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            ping,
            snapshot,
            history,
            top_remotes,
            reconnect
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            std::thread::spawn(move || loop {
                let _ = handle.emit("live-update", poll());
                std::thread::sleep(std::time::Duration::from_secs(1));
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error al arrancar CaudalGhost");
}

#[cfg(test)]
mod tests {
    use super::*;
    use caudalghost_core::iface::{Clase, Clases};
    use caudalghost_core::proto::TotalRow;

    #[test]
    fn el_encabezado_suma_solo_la_red_fisica() {
        let fila = |iface: &str, rx, tx| TotalRow {
            iface: iface.into(),
            rx,
            tx,
        };
        let mut clases = Clases::default();
        clases.poner("corp0", Clase::Virtual);
        let filas = [
            fila("corp0", 100, 10),
            fila("lo", 40, 40),
            fila("wlp2s0", 105, 11),
        ];
        let (suman, red) = total_de_red(&filas, &clases);
        assert_eq!(suman, ["wlp2s0"]);
        assert_eq!(red, Caudal { rx: 105, tx: 11 });
    }
}
