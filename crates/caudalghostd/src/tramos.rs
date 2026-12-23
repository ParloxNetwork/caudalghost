//! Reparto de un rango histórico entre las capas (minuto, hora, día).
//!
//! Las tres consultas del histórico (totales, serie y hosts) usan esta única función,
//! así que ninguna puede contar dos veces un trozo ni saltárselo:
//!
//! - Los tramos de un rango son **contiguos**: donde termina uno empieza el siguiente.
//! - La posición de un corte depende **solo del corte**, no del rango. Por eso dos
//!   rangos seguidos (`[a, b)` y `[b, c)`) suman exactamente lo mismo que `[a, c)`.

pub const HORA: i64 = 3_600;
pub const DIA: i64 = 86_400;

/// Tablas de una familia y cuánto conserva cada nivel (el día se guarda para siempre).
#[derive(Debug, Clone, Copy)]
pub struct Capas {
    pub minuto: &'static str,
    pub hora: &'static str,
    pub dia: &'static str,
    pub ret_minuto: i64,
    pub ret_hora: i64,
    /// Dónde se guardan sus `Marcas` (claves de la tabla `meta`).
    pub marca_hora: &'static str,
    pub marca_dia: &'static str,
    pub poda_minuto: &'static str,
    pub poda_hora: &'static str,
}

/// Qué hay de verdad en cada capa. No se puede deducir del reloj: puede saltar, y la
/// agregación y la poda, retrasarse.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Marcas {
    /// Antes de aquí, la tabla de horas está completa.
    pub hora: i64,
    /// Y antes de aquí, la de días.
    pub dia: i64,
    /// Desde aquí están todos los minutos; antes, se han borrado.
    pub sin_minutos: i64,
    /// Y desde aquí, todas las horas.
    pub sin_horas: i64,
}

/// Un paso de la agregación: los cubos de `gran` segundos de `a` salen de sumar `de`.
#[derive(Debug, Clone, Copy)]
pub struct Nivel {
    pub de: &'static str,
    pub a: &'static str,
    pub gran: i64,
    /// Dónde se anota hasta dónde se ha llegado.
    pub marca: &'static str,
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
pub fn piso(t: i64, g: i64) -> i64 {
    t - t.rem_euclid(g)
}

/// Lleva `t` al múltiplo de `g` más cercano.
fn cercano(t: i64, g: i64) -> i64 {
    piso(t.saturating_add(g / 2), g)
}

impl Capas {
    /// Los dos pasos de la agregación, en el orden en que hay que darlos.
    pub fn niveles(&self) -> [Nivel; 2] {
        [
            Nivel {
                de: self.minuto,
                a: self.hora,
                gran: HORA,
                marca: self.marca_hora,
            },
            Nivel {
                de: self.hora,
                a: self.dia,
                gran: DIA,
                marca: self.marca_dia,
            },
        ]
    }

    /// Los minutos de antes de aquí sobran. Cae en hora exacta: así la hora que queda
    /// partida por la retención conserva TODOS sus minutos.
    pub fn sobran_minutos(&self, now: i64) -> i64 {
        piso(now - self.ret_minuto, HORA)
    }

    /// Las horas de antes de aquí sobran. Cae en día UTC exacto, por lo mismo.
    pub fn sobran_horas(&self, now: i64) -> i64 {
        piso(now - self.ret_hora, DIA)
    }

    /// Primer instante del que quedan todos los minutos. Donde ya faltan horas, no se puede
    /// cortar por minutos.
    fn minutos_desde(&self, now: i64, marcas: Marcas) -> i64 {
        self.sobran_minutos(now)
            .max(marcas.sin_minutos)
            .max(self.horas_desde(now, marcas))
    }

    /// Primer instante del que quedan todas las horas.
    fn horas_desde(&self, now: i64, marcas: Marcas) -> i64 {
        self.sobran_horas(now).max(marcas.sin_horas)
    }

    /// Dónde cae de verdad un corte: exacto mientras hay minutos; si no, en la hora o
    /// el día UTC más cercano, que es lo más fino que se conserva.
    fn corte(&self, t: i64, now: i64, marcas: Marcas) -> i64 {
        if t >= self.minutos_desde(now, marcas) {
            t
        } else if t >= self.horas_desde(now, marcas) {
            cercano(t, HORA)
        } else {
            cercano(t, DIA)
        }
    }

    /// Reparte `[start, end)` en tramos contiguos, de la capa más gruesa a la más fina.
    pub fn repartir(&self, start: i64, end: i64, now: i64, marcas: Marcas) -> Vec<Tramo> {
        let (a, b) = (self.corte(start, now, marcas), self.corte(end, now, marcas));
        if start >= end || a >= b {
            return Vec::new();
        }
        // Cada capa llega hasta donde está completa, y la siguiente, más fina, continúa
        // desde ese mismo punto. Eso lo dice la marca, no el reloj.
        let fin_hora = if a >= self.minutos_desde(now, marcas) {
            a // aún hay minutos de todo el rango: es lo más exacto
        } else {
            piso(b, HORA).min(marcas.hora).max(a)
        };
        let fin_dia = if a >= self.horas_desde(now, marcas) {
            a
        } else {
            piso(fin_hora, DIA).min(marcas.dia).max(a)
        };
        [
            (self.dia, DIA, a, fin_dia),
            (self.hora, HORA, fin_dia, fin_hora),
            (self.minuto, 60, fin_hora, b),
        ]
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
        marca_hora: "mh",
        marca_dia: "md",
        poda_minuto: "pm",
        poda_hora: "ph",
    };
    /// 2026-06-10 15:23:41 UTC: ni hora ni día exactos.
    const NOW: i64 = 1_781_105_021;
    /// Lo normal: agregado hasta la hora y el día en curso.
    const AL_DIA: Marcas = Marcas {
        hora: NOW / HORA * HORA,
        dia: NOW / DIA * DIA,
        sin_minutos: 0,
        sin_horas: 0,
    };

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
            C.repartir(NOW - 3_601, NOW, NOW, AL_DIA),
            [t("m", 60, NOW - 3_601, NOW)]
        );
    }

    #[test]
    fn todo_el_registro_usa_las_tres_capas() {
        // La TUI lo pide cada segundo: debe leer pocos minutos (solo la hora en curso).
        let (dia, hora) = (piso(NOW, DIA), piso(NOW, HORA));
        assert_eq!(
            C.repartir(0, i64::MAX, NOW, AL_DIA),
            [
                t("d", DIA, 0, dia),
                t("h", HORA, dia, hora),
                t("m", 60, hora, i64::MAX)
            ]
        );
    }

    #[test]
    fn un_rango_vacio_o_invertido_no_tiene_tramos() {
        assert!(C.repartir(NOW, NOW, NOW, AL_DIA).is_empty());
        assert!(C.repartir(NOW, NOW - 60, NOW, AL_DIA).is_empty());
    }

    #[test]
    fn un_dia_local_viejo_cae_en_el_dia_utc_que_mas_se_le_parece() {
        // Día local de Ecuador (UTC-5) de hace casi tres años: va de las 05:00 UTC a las
        // 05:00 UTC del siguiente. Comparte 19 h con su mismo día UTC y 5 h con el otro.
        let dia_utc = piso(NOW - 1_000 * DIA, DIA);
        let r = C.repartir(dia_utc + 5 * HORA, dia_utc + DIA + 5 * HORA, NOW, AL_DIA);
        assert_eq!(r, [t("d", DIA, dia_utc, dia_utc + DIA)]);
        // Y uno de Japón (UTC+9): va de las 15:00 UTC del anterior a las 15:00 UTC.
        let r = C.repartir(dia_utc - 9 * HORA, dia_utc + 15 * HORA, NOW, AL_DIA);
        assert_eq!(r, [t("d", DIA, dia_utc, dia_utc + DIA)]);
    }

    #[test]
    fn los_tramos_son_contiguos_y_no_se_pasan_del_rango() {
        let mut azar = Azar(1);
        for _ in 0..5_000 {
            let start = NOW - azar.hasta(1_200 * DIA);
            let end = start + 1 + azar.hasta(NOW + 3_600 - start);
            let r = C.repartir(start, end, NOW, AL_DIA);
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
                    "m" => (C.sobran_minutos(NOW), i64::MAX),
                    "h" => (C.sobran_horas(NOW), piso(NOW, HORA)),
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
            C.sobran_minutos(NOW),
            C.sobran_horas(NOW),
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
            let fin_de_uno = C.repartir(a, b, NOW, AL_DIA).last().map(|x| x.hasta);
            let inicio_del_otro = C.repartir(b, c, NOW, AL_DIA).first().map(|x| x.desde);
            if let (Some(x), Some(y)) = (fin_de_uno, inicio_del_otro) {
                assert_eq!(x, y, "el corte {b} se movió: duplica o pierde datos");
            }
        }
    }

    #[test]
    fn lo_que_no_esta_agregado_se_lee_de_la_capa_mas_fina() {
        // La agregación va tres horas atrasada (la base estuvo ocupada) y el día de ayer no
        // se ha cerrado: esas horas solo existen como minutos.
        let (dia, hora) = (AL_DIA.dia - DIA, AL_DIA.hora - 3 * HORA);
        assert_eq!(
            C.repartir(
                0,
                NOW,
                NOW,
                Marcas {
                    hora,
                    dia,
                    ..AL_DIA
                }
            ),
            [
                t("d", DIA, 0, dia),
                t("h", HORA, dia, hora),
                t("m", 60, hora, NOW)
            ]
        );
        // Base nueva: todavía no hay nada agregado.
        let inicio = NOW - 200 * DIA;
        let r = C.repartir(inicio, NOW, NOW, Marcas::default());
        assert_eq!(r, [t("m", 60, cercano(inicio, HORA), NOW)]);
    }

    #[test]
    fn con_la_marca_en_el_futuro_las_capas_gruesas_valen_tambien_para_hoy() {
        // El reloj estuvo adelantado y la marca se quedó allí. Desde entonces cada minuto se
        // suma también a su hora y a su día al guardarlo, así que están completas; y de
        // aquellos minutos puede que ya no quede nada.
        let futuro = Marcas {
            hora: AL_DIA.hora + 900 * DIA,
            dia: AL_DIA.dia + 900 * DIA,
            ..AL_DIA
        };
        assert_eq!(
            C.repartir(0, i64::MAX, NOW, futuro),
            [
                t("d", DIA, 0, futuro.dia),
                t("h", HORA, futuro.dia, futuro.hora),
                t("m", 60, futuro.hora, i64::MAX)
            ]
        );
        // Un rango que acaba a media hora termina en minutos, como siempre.
        assert_eq!(
            C.repartir(0, NOW, NOW, futuro),
            C.repartir(0, NOW, NOW, AL_DIA)
        );
    }

    #[test]
    fn de_lo_que_ya_se_borro_se_lee_la_capa_siguiente() {
        // Con el reloj adelantado se podó lo de esta mañana. Al volver a la hora buena, sus
        // horas siguen ahí; los minutos solo existen desde entonces.
        let hora = AL_DIA.hora;
        let marcas = Marcas {
            hora: hora + 8 * DIA,
            dia: AL_DIA.dia + 8 * DIA,
            sin_minutos: hora,
            sin_horas: 0,
        };
        assert_eq!(
            C.repartir(AL_DIA.dia, NOW, NOW, marcas),
            [t("h", HORA, AL_DIA.dia, hora), t("m", 60, hora, NOW)]
        );
        assert_eq!(
            C.repartir(NOW - 600, NOW, NOW, marcas),
            [t("m", 60, NOW - 600, NOW)],
            "lo nuevo, al minuto"
        );
        let sin_horas = Marcas {
            sin_horas: AL_DIA.dia,
            ..marcas
        };
        assert_eq!(
            C.repartir(AL_DIA.dia - DIA, NOW, NOW, sin_horas)[0],
            t("d", DIA, AL_DIA.dia - DIA, AL_DIA.dia)
        );
    }

    #[test]
    fn los_tramos_siguen_siendo_contiguos_con_cualquier_marca() {
        let mut azar = Azar(23);
        for _ in 0..5_000 {
            let start = NOW - azar.hasta(1_200 * DIA);
            let end = start + 1 + azar.hasta(NOW + 3_600 - start);
            let marcas = Marcas {
                hora: piso(NOW + 30 * DIA - azar.hasta(1_300 * DIA), HORA),
                dia: piso(NOW + 30 * DIA - azar.hasta(1_300 * DIA), DIA),
                ..AL_DIA
            };
            let r = C.repartir(start, end, NOW, marcas);
            let normal = C.repartir(start, end, NOW, AL_DIA);
            // Se lea de donde se lea, el rango cubierto es el mismo.
            assert_eq!(
                (r.first().map(|x| x.desde), r.last().map(|x| x.hasta)),
                (
                    normal.first().map(|x| x.desde),
                    normal.last().map(|x| x.hasta)
                ),
                "[{start}, {end}) con {marcas:?}"
            );
            for par in r.windows(2) {
                assert_eq!(par[0].hasta, par[1].desde, "{r:?}");
                assert!(par[0].gran > par[1].gran, "{r:?}");
            }
            for x in &r {
                let tope = match x.tabla {
                    "h" => marcas.hora,
                    "d" => marcas.dia,
                    _ => i64::MAX,
                };
                assert!(x.desde < x.hasta && x.hasta <= tope, "{x:?} con {marcas:?}");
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
