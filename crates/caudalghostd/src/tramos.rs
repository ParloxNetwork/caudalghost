//! Reparto de un rango histórico entre las capas (minuto, hora, día).
//!
//! Las tres consultas del histórico (totales, serie y hosts) usan esta única función,
//! así que ninguna puede contar dos veces un trozo ni saltárselo:
//!
//! - Los tramos de un rango son **contiguos**: donde termina uno empieza el siguiente.
//! - La posición de un corte depende **solo del corte**, no del rango. Por eso dos
//!   rangos seguidos (`[a, b)` y `[b, c)`) suman exactamente lo mismo que `[a, c)`.

const HORA: i64 = 3_600;
const DIA: i64 = 86_400;

/// Tablas de una familia y cuánto conserva cada nivel (el día se guarda para siempre).
#[derive(Debug, Clone, Copy)]
pub struct Capas {
    pub minuto: &'static str,
    pub hora: &'static str,
    pub dia: &'static str,
    pub ret_minuto: i64,
    pub ret_hora: i64,
}

/// Trozo `[desde, hasta)` de un rango, servido por una tabla.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tramo {
    pub tabla: &'static str,
    /// Segundos que abarca cada fila de esa tabla.
    pub gran: i64,
    pub desde: i64,
    pub hasta: i64,
}

/// Baja `t` al múltiplo de `g` anterior.
fn piso(t: i64, g: i64) -> i64 {
    t - t.rem_euclid(g)
}

/// Lleva `t` al múltiplo de `g` más cercano.
fn cercano(t: i64, g: i64) -> i64 {
    piso(t.saturating_add(g / 2), g)
}

impl Capas {
    /// Primer instante con minutos guardados. Cae en hora exacta: así la hora que
    /// queda partida por la retención conserva TODOS sus minutos.
    pub fn minutos_desde(&self, now: i64) -> i64 {
        piso(now - self.ret_minuto, HORA)
    }

    /// Primer instante con horas guardadas. Cae en día UTC exacto, por lo mismo.
    pub fn horas_desde(&self, now: i64) -> i64 {
        piso(now - self.ret_hora, DIA)
    }

    /// Dónde cae de verdad un corte: exacto mientras hay minutos; si no, en la hora o
    /// el día UTC más cercano, que es lo más fino que se conserva.
    fn corte(&self, t: i64, now: i64) -> i64 {
        if t >= self.minutos_desde(now) {
            t
        } else if t >= self.horas_desde(now) {
            cercano(t, HORA)
        } else {
            cercano(t, DIA)
        }
    }

    /// Reparte `[start, end)` en tramos contiguos, de la capa más gruesa a la más fina.
    pub fn repartir(&self, start: i64, end: i64, now: i64) -> Vec<Tramo> {
        let (a, b) = (self.corte(start, now), self.corte(end, now));
        if start >= end || a >= b {
            return Vec::new();
        }
        let minuto = |desde| (self.minuto, 60, desde, b);
        let tramos = if a >= self.minutos_desde(now) {
            vec![minuto(a)]
        } else {
            // La hora y el día en curso aún no están agregados: hasta ahí llega cada
            // capa, y la siguiente, más fina, continúa desde ese mismo punto.
            let fin_hora = piso(b.min(now), HORA);
            if a >= self.horas_desde(now) {
                vec![(self.hora, HORA, a, fin_hora), minuto(fin_hora)]
            } else {
                let fin_dia = piso(fin_hora, DIA);
                vec![
                    (self.dia, DIA, a, fin_dia),
                    (self.hora, HORA, fin_dia, fin_hora),
                    minuto(fin_hora),
                ]
            }
        };
        tramos
            .into_iter()
            .filter(|(_, _, desde, hasta)| desde < hasta)
            .map(|(tabla, gran, desde, hasta)| Tramo {
                tabla,
                gran,
                desde,
                hasta,
            })
            .collect()
    }
}

/// `SELECT cols FROM tabla WHERE ts…` de cada tramo, unidos. Los límites son `i64`
/// nuestros y las tablas, constantes: nada de esto es entrada del usuario.
pub fn sql(cols: &str, tramos: &[Tramo], filtro: &str) -> String {
    tramos
        .iter()
        .map(|t| {
            format!(
                "SELECT {cols} FROM {} WHERE ts >= {} AND ts < {} {filtro}",
                t.tabla, t.desde, t.hasta
            )
            .trim_end()
            .to_string()
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const C: Capas = Capas {
        minuto: "m",
        hora: "h",
        dia: "d",
        ret_minuto: 90 * DIA,
        ret_hora: 730 * DIA,
    };
    /// 2026-06-10 15:23:41 UTC: ni hora ni día exactos.
    const NOW: i64 = 1_781_105_021;

    fn t(tabla: &'static str, gran: i64, desde: i64, hasta: i64) -> Tramo {
        Tramo {
            tabla,
            gran,
            desde,
            hasta,
        }
    }

    /// Generador determinista (LCG): mismas ventanas en cada corrida.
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

    #[test]
    fn reciente_es_solo_minutos_y_exacto() {
        assert_eq!(
            C.repartir(NOW - 3_601, NOW, NOW),
            [t("m", 60, NOW - 3_601, NOW)]
        );
    }

    #[test]
    fn todo_el_registro_usa_las_tres_capas() {
        // La TUI lo pide cada segundo: debe leer pocos minutos (solo la hora en curso).
        let (dia, hora) = (piso(NOW, DIA), piso(NOW, HORA));
        assert_eq!(
            C.repartir(0, i64::MAX, NOW),
            [
                t("d", DIA, 0, dia),
                t("h", HORA, dia, hora),
                t("m", 60, hora, i64::MAX)
            ]
        );
    }

    #[test]
    fn un_rango_vacio_o_invertido_no_tiene_tramos() {
        assert!(C.repartir(NOW, NOW, NOW).is_empty());
        assert!(C.repartir(NOW, NOW - 60, NOW).is_empty());
    }

    #[test]
    fn un_dia_local_viejo_cae_en_el_dia_utc_que_mas_se_le_parece() {
        // Día local de Ecuador (UTC-5) de hace casi tres años: va de las 05:00 UTC a las
        // 05:00 UTC del siguiente. Comparte 19 h con su mismo día UTC y 5 h con el otro.
        let dia_utc = piso(NOW - 1_000 * DIA, DIA);
        let r = C.repartir(dia_utc + 5 * HORA, dia_utc + DIA + 5 * HORA, NOW);
        assert_eq!(r, [t("d", DIA, dia_utc, dia_utc + DIA)]);
        // Y uno de Japón (UTC+9): va de las 15:00 UTC del anterior a las 15:00 UTC.
        let r = C.repartir(dia_utc - 9 * HORA, dia_utc + 15 * HORA, NOW);
        assert_eq!(r, [t("d", DIA, dia_utc, dia_utc + DIA)]);
    }

    #[test]
    fn los_tramos_son_contiguos_y_no_se_pasan_del_rango() {
        let mut azar = Azar(1);
        for _ in 0..5_000 {
            let start = NOW - azar.hasta(1_200 * DIA);
            let end = start + 1 + azar.hasta(NOW + 3_600 - start);
            let r = C.repartir(start, end, NOW);
            for par in r.windows(2) {
                assert_eq!(
                    par[0].hasta, par[1].desde,
                    "hueco o solape en [{start}, {end}): {r:?}"
                );
                assert!(par[0].gran > par[1].gran, "capas desordenadas: {r:?}");
            }
            for x in &r {
                assert!(x.desde < x.hasta, "tramo vacío: {r:?}");
                // Cada tabla solo se consulta donde conserva datos y ya está completa.
                let (min, max) = match x.tabla {
                    "m" => (C.minutos_desde(NOW), i64::MAX),
                    "h" => (C.horas_desde(NOW), piso(NOW, HORA)),
                    _ => (i64::MIN, piso(NOW, DIA)),
                };
                assert!(
                    x.desde >= min && x.hasta <= max,
                    "{x:?} fuera de lo guardado"
                );
                // Los bordes caen en filas enteras de esa tabla (el minuto es exacto).
                if x.tabla != "m" {
                    assert_eq!((x.desde % x.gran, x.hasta % x.gran), (0, 0), "{x:?}");
                }
            }
            if let (Some(a), Some(b)) = (r.first(), r.last()) {
                assert!((a.desde - start).abs() <= DIA / 2 && (b.hasta - end).abs() <= DIA / 2);
            }
        }
    }

    #[test]
    fn rangos_seguidos_cubren_lo_mismo_que_el_rango_entero() {
        // El corte cae siempre en el mismo sitio, sea fin de un rango o inicio del otro,
        // también junto a los límites de retención (donde cambia la precisión).
        let mut azar = Azar(7);
        let limites = [
            C.minutos_desde(NOW),
            C.horas_desde(NOW),
            NOW - C.ret_minuto,
            NOW - C.ret_hora,
        ];
        for i in 0..5_000 {
            let b = if i % 2 == 0 {
                NOW - azar.hasta(1_000 * DIA)
            } else {
                limites[(i / 2) % 4] + azar.hasta(2 * DIA) - DIA
            };
            let (a, c) = (
                b - 1 - azar.hasta(200 * DIA),
                (b + 1 + azar.hasta(200 * DIA)).min(NOW),
            );
            let fin_de_uno = C.repartir(a, b, NOW).last().map(|x| x.hasta);
            let inicio_del_otro = C.repartir(b, c, NOW).first().map(|x| x.desde);
            if let (Some(x), Some(y)) = (fin_de_uno, inicio_del_otro) {
                assert_eq!(x, y, "el corte {b} se movió: duplica o pierde datos");
            }
        }
    }

    #[test]
    fn sql_une_un_select_por_tramo() {
        let r = [t("h", HORA, 0, 3_600), t("m", 60, 3_600, 3_660)];
        assert_eq!(
            sql("app, rx, tx", &r, "AND app = :app"),
            "SELECT app, rx, tx FROM h WHERE ts >= 0 AND ts < 3600 AND app = :app \
             UNION ALL SELECT app, rx, tx FROM m WHERE ts >= 3600 AND ts < 3660 AND app = :app"
        );
    }
}
