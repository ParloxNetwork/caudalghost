use crate::iface::Clase;
use serde::{Deserialize, Serialize};

/// Contadores absolutos de una interfaz en un instante (lectura cruda de sysfs).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IfaceCounters {
    pub iface: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    /// Física, virtual o loopback: decide si suma en el total de red.
    pub clase: Clase,
}

/// Bytes movidos por una interfaz en un intervalo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IfaceDelta {
    pub iface: String,
    pub rx: u64,
    pub tx: u64,
}

/// Bytes movidos por una aplicación en un intervalo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppDelta {
    pub app: String,
    pub rx: u64,
    pub tx: u64,
}

/// Bytes movidos por una app hacia un host remoto en un intervalo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppRemoteDelta {
    pub app: String,
    pub host: String,
    pub rx: u64,
    pub tx: u64,
}

/// Muestra por-segundo de la vista en vivo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub ts: i64,
    pub deltas: Vec<IfaceDelta>,
    /// Por-app: solo se llena en ticks de drenado eBPF (~cada 2 s); vacío entre ellos.
    #[serde(default)]
    pub apps: Vec<AppDelta>,
    /// Por (app, host remoto): solo se llena en ticks de drenado eBPF; vacío entre ellos.
    #[serde(default)]
    pub flows: Vec<AppRemoteDelta>,
}

/// Segundos que abarcan unas muestras seguidas, para convertir sus totales en tasas. Sale
/// de sus marcas de tiempo, no de cuántas son: el daemon puede muestrear cada 5 s.
pub fn segundos(muestras: &[Sample]) -> u64 {
    let n = muestras.len() as i64;
    match (muestras.first(), muestras.last()) {
        // Entre n muestras hay n-1 intervalos, pero cada una trae los bytes del suyo.
        (Some(a), Some(b)) if b.ts > a.ts => ((b.ts - a.ts) * n / (n - 1)) as u64,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cada(paso: i64, n: i64) -> Vec<Sample> {
        (0..n)
            .map(|i| Sample {
                ts: 1_000 + i * paso,
                deltas: vec![],
                apps: vec![],
                flows: vec![],
            })
            .collect()
    }

    #[test]
    fn los_segundos_salen_del_tiempo_y_no_del_numero_de_muestras() {
        assert_eq!(segundos(&cada(1, 60)), 60);
        assert_eq!(segundos(&cada(5, 60)), 300);
        assert_eq!(segundos(&cada(1, 7)), 7);
    }

    #[test]
    fn nunca_es_cero() {
        assert_eq!(segundos(&[]), 1);
        assert_eq!(segundos(&cada(1, 1)), 1);
        assert_eq!(segundos(&cada(0, 5)), 1); // reloj parado: no dividir entre cero
    }
}
