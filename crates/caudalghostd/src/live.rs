use caudalghost_core::iface::Clases;
use caudalghost_core::types::Sample;
use std::collections::VecDeque;

/// Últimos N segundos de muestras, solo en RAM (capa "live" del spec).
pub struct LiveRing {
    cap: usize,
    buf: VecDeque<Sample>,
    clases: Clases,
}

impl LiveRing {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            buf: VecDeque::with_capacity(cap),
            clases: Clases::default(),
        }
    }

    /// Clase de cada interfaz vista (viaja con las muestras a los clientes).
    pub fn clases(&self) -> &Clases {
        &self.clases
    }

    pub fn clases_mut(&mut self) -> &mut Clases {
        &mut self.clases
    }

    pub fn push(&mut self, s: Sample) {
        if self.buf.len() == self.cap {
            self.buf.pop_front();
        }
        self.buf.push_back(s);
    }

    /// Muestras de los últimos `secs` segundos, en orden cronológico. Por tiempo y no por
    /// número: tras suspender el equipo, las de antes no son «ahora».
    pub fn ultimos(&self, secs: i64, now: i64) -> Vec<Sample> {
        self.buf
            .iter()
            .filter(|s| s.ts > now - secs && s.ts <= now)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use caudalghost_core::types::Sample;

    fn s(ts: i64) -> Sample {
        Sample {
            ts,
            deltas: vec![],
            apps: vec![],
            flows: vec![],
        }
    }

    #[test]
    fn capacidad_fija_descarta_lo_viejo() {
        let mut r = LiveRing::new(3);
        for t in 0..5 {
            r.push(s(t));
        }
        let last = r.ultimos(10, 4);
        assert_eq!(last.iter().map(|x| x.ts).collect::<Vec<_>>(), vec![2, 3, 4]);
    }

    #[test]
    fn la_ventana_es_de_tiempo_y_no_de_muestras() {
        let mut r = LiveRing::new(100);
        for t in (0..6).chain(7_200..7_203) {
            r.push(s(t)); // el equipo estuvo dos horas suspendido
        }
        let ts = |v: Vec<Sample>| v.iter().map(|x| x.ts).collect::<Vec<_>>();
        assert_eq!(
            ts(r.ultimos(60, 7_202)),
            [7_200, 7_201, 7_202],
            "lo de antes no es «ahora»"
        );
        assert_eq!(ts(r.ultimos(2, 7_202)), [7_201, 7_202]);
        assert_eq!(
            ts(r.ultimos(60, 5)),
            [0, 1, 2, 3, 4, 5],
            "reloj atrasado: sin el futuro"
        );
    }
}
