use crate::proto::Bucket;
use crate::retention::{HOUR_RETENTION_SECS, MINUTE_RETENTION_SECS};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::ZonedDateTime;

/// Ventana temporal [start, end) en epoch UTC.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    pub start: i64,
    pub end: i64,
}

// Cortes de día ("hoy", "ayer", "este-mes", "este-anio", "dia:", "rango:"): van del
// PRIMER INSTANTE de un día civil al primer instante del día siguiente, en la zona
// horaria de `now`. Así respetan los días de 23/25 h de los cambios de horario y las
// zonas donde ese día la medianoche no existe (el día empieza, p. ej., a la 01:00).

/// Primer instante del día civil `d` en la zona `tz` (epoch UTC).
pub(crate) fn inicio_de_dia(d: Date, tz: &TimeZone) -> Result<i64, jiff::Error> {
    Ok(d.to_zoned_datetime(tz.clone())?.timestamp().as_second())
}

/// Lista canónica de tokens de rango válidos, en español, para reutilizar en
/// el `--help` de la CLI y en el mensaje de error de `resolve`.
pub fn tokens_ayuda() -> &'static str {
    "5m, 1h, 24h, 7d, 30d, 90d, 365d, hoy, ayer, este-mes, este-anio, \
     dia:YYYY-MM-DD, rango:YYYY-MM-DD:YYYY-MM-DD"
}

/// Tokens: 5m, 1h, 24h, 7d, 30d, 90d, 365d, hoy, ayer, este-mes, este-anio, dia:YYYY-MM-DD, rango:YYYY-MM-DD:YYYY-MM-DD
pub fn resolve(token: &str, now: &ZonedDateTime) -> Result<Window, String> {
    let end = now.timestamp().as_second();
    let tz = now.time_zone();
    let hoy = now.date();
    // Primer instante del día civil `d` en la zona de `now`.
    let inicio = |d: Date| -> Result<i64, String> {
        inicio_de_dia(d, tz).map_err(|e| format!("no pude calcular el inicio del día {d}: {e}"))
    };
    // Fin exclusivo del día civil `d`: el primer instante del día siguiente.
    let fin_de = |d: Date| -> Result<i64, String> {
        let siguiente = d
            .tomorrow()
            .map_err(|_| format!("fecha fuera de rango: {d}"))?;
        inicio(siguiente)
    };
    // Mismo formato que aceptaba la versión con chrono (`%Y-%m-%d`).
    let fecha = |s: &str| Date::strptime("%Y-%m-%d", s);
    let rel = |secs: i64| Window {
        start: end - secs,
        end,
    };
    let w = match token {
        "5m" => rel(300),
        "1h" => rel(3_600),
        "24h" => rel(86_400),
        "7d" => rel(7 * 86_400),
        "30d" => rel(30 * 86_400),
        "90d" => rel(90 * 86_400),
        "365d" => rel(365 * 86_400),
        "hoy" => Window {
            start: inicio(hoy)?,
            end,
        },
        "ayer" => {
            let ayer = hoy
                .yesterday()
                .map_err(|_| format!("fecha fuera de rango: {hoy}"))?;
            Window {
                start: inicio(ayer)?,
                end: inicio(hoy)?,
            }
        }
        "este-mes" => Window {
            start: inicio(hoy.first_of_month())?,
            end,
        },
        "este-anio" => Window {
            start: inicio(hoy.first_of_year())?,
            end,
        },
        t if t.starts_with("dia:") => {
            let d = fecha(&t[4..])
                .map_err(|_| format!("fecha inválida en '{t}', formato dia:YYYY-MM-DD"))?;
            Window {
                start: inicio(d)?,
                end: fin_de(d)?,
            }
        }
        t if t.starts_with("rango:") => {
            let rest = &t["rango:".len()..];
            let (a, b) = rest.split_once(':').ok_or_else(|| {
                format!("rango inválido '{t}', formato rango:YYYY-MM-DD:YYYY-MM-DD")
            })?;
            let d1 = fecha(a).map_err(|_| format!("fecha inicial inválida en '{t}'"))?;
            let d2 = fecha(b).map_err(|_| format!("fecha final inválida en '{t}'"))?;
            if d1 > d2 {
                return Err(format!("rango invertido: {d1} posterior a {d2}"));
            }
            Window {
                start: inicio(d1)?,
                end: fin_de(d2)?,
            }
        }
        _ => {
            return Err(format!(
                "rango desconocido: '{token}'. Válidos: {}",
                tokens_ayuda()
            ));
        }
    };
    Ok(w)
}

/// Elige el cubo temporal para graficar [start, end): respeta la granularidad
/// mínima de la capa fuente (por antigüedad de `start`, mismo umbral que
/// `storage::query_series`) y apunta a un número manejable de puntos según la
/// duración de la ventana.
pub fn pick_bucket(start: i64, end: i64, now: i64) -> Bucket {
    let min = if start >= now - MINUTE_RETENTION_SECS {
        Bucket::Minute
    } else if start >= now - HOUR_RETENTION_SECS {
        Bucket::Hour
    } else {
        Bucket::Day
    };
    let dur = (end - start).max(0);
    let desired = if dur <= 3 * 3_600 {
        Bucket::Minute
    } else if dur <= 14 * 86_400 {
        Bucket::Hour
    } else {
        Bucket::Day
    };
    desired.max(min)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil;
    use jiff::tz::{self, TimeZone};

    // Zona fija UTC-5 (sin horario de verano): los tests no dependen de la zona
    // horaria de la máquina que corre `cargo test`.
    fn zona() -> TimeZone {
        TimeZone::fixed(tz::offset(-5))
    }

    // "Ahora" fijo en la zona `tz`.
    fn en(tz: TimeZone, y: i16, m: i8, d: i8, h: i8, min: i8) -> ZonedDateTime {
        civil::date(y, m, d)
            .at(h, min, 0, 0)
            .to_zoned_datetime(tz)
            .unwrap()
    }

    // Mié 2026-06-10 15:30:00 (UTC-5) como "ahora" fijo.
    fn now() -> ZonedDateTime {
        en(zona(), 2026, 6, 10, 15, 30)
    }

    // Instante absoluto escrito con su offset explícito: el valor esperado no
    // depende de la lógica de días que se está probando.
    fn ts(s: &str) -> i64 {
        s.parse::<jiff::Timestamp>().unwrap().as_second()
    }

    // Este de EE. UU. (regla POSIX, sin depender del tzdb del sistema): el
    // 2026-03-08 se adelanta el reloj (día de 23 h) y el 2026-11-01 se atrasa (25 h).
    fn zona_eeuu_este() -> TimeZone {
        TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap()
    }

    // Chile (regla POSIX): el cambio es a las 24:00 del primer sábado de septiembre,
    // así que el domingo 2026-09-06 no tiene medianoche y empieza a la 01:00.
    fn zona_chile() -> TimeZone {
        TimeZone::posix("<-04>4<-03>,M9.1.6/24,M4.1.6/24").unwrap()
    }

    #[test]
    fn rangos_relativos() {
        let n = now().timestamp().as_second();
        assert_eq!(
            resolve("5m", &now()).unwrap(),
            Window {
                start: n - 300,
                end: n
            }
        );
        assert_eq!(
            resolve("1h", &now()).unwrap(),
            Window {
                start: n - 3_600,
                end: n
            }
        );
        assert_eq!(
            resolve("24h", &now()).unwrap(),
            Window {
                start: n - 86_400,
                end: n
            }
        );
        assert_eq!(
            resolve("7d", &now()).unwrap(),
            Window {
                start: n - 7 * 86_400,
                end: n
            }
        );
        assert_eq!(
            resolve("30d", &now()).unwrap(),
            Window {
                start: n - 30 * 86_400,
                end: n
            }
        );
        assert_eq!(
            resolve("90d", &now()).unwrap(),
            Window {
                start: n - 90 * 86_400,
                end: n
            }
        );
        assert_eq!(
            resolve("365d", &now()).unwrap(),
            Window {
                start: n - 365 * 86_400,
                end: n
            }
        );
    }

    #[test]
    fn hoy_y_ayer_parten_de_medianoche_local() {
        let hoy = resolve("hoy", &now()).unwrap();
        let medianoche = ts("2026-06-10T00:00:00-05:00");
        assert_eq!(
            hoy,
            Window {
                start: medianoche,
                end: now().timestamp().as_second()
            }
        );
        let ayer = resolve("ayer", &now()).unwrap();
        assert_eq!(
            ayer,
            Window {
                start: medianoche - 86_400,
                end: medianoche
            }
        );
    }

    #[test]
    fn este_mes_y_este_anio() {
        let mes = resolve("este-mes", &now()).unwrap();
        assert_eq!(mes.start, ts("2026-06-01T00:00:00-05:00"));
        let anio = resolve("este-anio", &now()).unwrap();
        assert_eq!(anio.start, ts("2026-01-01T00:00:00-05:00"));
    }

    #[test]
    fn dia_especifico() {
        let w = resolve("dia:2026-06-01", &now()).unwrap();
        let d = ts("2026-06-01T00:00:00-05:00");
        assert_eq!(
            w,
            Window {
                start: d,
                end: d + 86_400
            }
        );
        assert_eq!(w.end - w.start, 86_400);
    }

    #[test]
    fn token_invalido() {
        assert!(resolve("banana", &now()).is_err());
        assert!(resolve("dia:junio", &now()).is_err());
        assert!(resolve("dia:2026-02-30", &now()).is_err());
        assert!(resolve("dia:2026-13-01", &now()).is_err());
    }

    #[test]
    fn rango_de_fechas_hasta_inclusivo() {
        let w = resolve("rango:2026-06-01:2026-06-05", &now()).unwrap();
        assert_eq!(
            w,
            Window {
                start: ts("2026-06-01T00:00:00-05:00"),
                end: ts("2026-06-06T00:00:00-05:00")
            }
        ); // incluye todo el 5
    }

    #[test]
    fn rango_de_un_solo_dia_equivale_a_dia() {
        let r = resolve("rango:2026-06-01:2026-06-01", &now()).unwrap();
        let d = resolve("dia:2026-06-01", &now()).unwrap();
        assert_eq!(r, d);
    }

    #[test]
    fn rango_invertido_o_invalido_es_error() {
        assert!(resolve("rango:2026-06-05:2026-06-01", &now()).is_err()); // A > B
        assert!(resolve("rango:2026-06-01", &now()).is_err()); // falta B
        assert!(resolve("rango:junio:julio", &now()).is_err()); // no ISO
    }

    #[test]
    fn los_cortes_de_dia_usan_la_zona_de_now() {
        // El mismo instante (03:00 UTC del 10-jun) es "10-jun" en UTC pero todavía
        // "9-jun" en UTC-5: "hoy" empieza en medianoches distintas.
        let instante = ts("2026-06-10T03:00:00Z");
        let utc = jiff::Timestamp::from_second(instante)
            .unwrap()
            .to_zoned_datetime(TimeZone::UTC);
        let ec = jiff::Timestamp::from_second(instante)
            .unwrap()
            .to_zoned_datetime(zona());
        assert_eq!(
            resolve("hoy", &utc).unwrap().start,
            ts("2026-06-10T00:00:00Z")
        );
        assert_eq!(
            resolve("hoy", &ec).unwrap().start,
            ts("2026-06-09T00:00:00-05:00")
        );
    }

    #[test]
    fn dia_con_cambio_de_horario_dura_23_o_25_horas() {
        let ahora = en(zona_eeuu_este(), 2026, 12, 1, 12, 0);
        let w = resolve("dia:2026-03-08", &ahora).unwrap();
        assert_eq!(
            w,
            Window {
                start: ts("2026-03-08T00:00:00-05:00"),
                end: ts("2026-03-09T00:00:00-04:00")
            }
        );
        assert_eq!(w.end - w.start, 23 * 3_600);
        let w = resolve("dia:2026-11-01", &ahora).unwrap();
        assert_eq!(
            w,
            Window {
                start: ts("2026-11-01T00:00:00-04:00"),
                end: ts("2026-11-02T00:00:00-05:00")
            }
        );
        assert_eq!(w.end - w.start, 25 * 3_600);
        // Un rango que cruza el cambio suma las horas reales (24 + 23).
        let r = resolve("rango:2026-03-07:2026-03-08", &ahora).unwrap();
        assert_eq!(r.end - r.start, 47 * 3_600);
    }

    #[test]
    fn ayer_tras_el_cambio_de_horario_es_el_dia_civil_completo() {
        // Lunes 2026-03-09 al mediodía: "ayer" es el domingo del cambio (23 h).
        let ahora = en(zona_eeuu_este(), 2026, 3, 9, 12, 0);
        assert_eq!(
            resolve("ayer", &ahora).unwrap(),
            Window {
                start: ts("2026-03-08T00:00:00-05:00"),
                end: ts("2026-03-09T00:00:00-04:00")
            }
        );
    }

    #[test]
    fn dia_sin_medianoche_empieza_en_su_primer_instante() {
        // Domingo 2026-09-06 en Chile: el reloj salta de las 23:59:59 del sábado a la
        // 01:00. La versión con chrono devolvía error TODO ese día en todos los
        // rangos (calculaba la medianoche de hoy aunque el token no la usara).
        let ahora = en(zona_chile(), 2026, 9, 6, 10, 0);
        assert_eq!(
            resolve("hoy", &ahora).unwrap().start,
            ts("2026-09-06T01:00:00-03:00")
        );
        assert!(resolve("5m", &ahora).is_ok());
        assert_eq!(
            resolve("ayer", &ahora).unwrap(),
            Window {
                start: ts("2026-09-05T00:00:00-04:00"),
                end: ts("2026-09-06T01:00:00-03:00")
            }
        );
        let w = resolve("dia:2026-09-06", &ahora).unwrap();
        assert_eq!(w.start, ts("2026-09-06T01:00:00-03:00"));
        assert_eq!(w.end - w.start, 23 * 3_600);
    }

    use crate::proto::Bucket;

    #[test]
    fn pick_bucket_rango_corto_reciente_minuto() {
        let now = 1_000_000_000;
        assert_eq!(
            crate::range::pick_bucket(now - 3_600, now, now),
            Bucket::Minute
        );
    }
    #[test]
    fn pick_bucket_dias_recientes_hora() {
        let now = 1_000_000_000;
        assert_eq!(
            crate::range::pick_bucket(now - 7 * 86_400, now, now),
            Bucket::Hour
        );
    }
    #[test]
    fn pick_bucket_rango_largo_dia() {
        let now = 1_000_000_000;
        assert_eq!(
            crate::range::pick_bucket(now - 30 * 86_400, now, now),
            Bucket::Day
        );
    }
    #[test]
    fn pick_bucket_respeta_granularidad_de_fuente_hora() {
        let now = 1_000_000_000;
        let start = now - 100 * 86_400;
        assert_eq!(
            crate::range::pick_bucket(start, start + 3_600, now),
            Bucket::Hour
        );
    }
    #[test]
    fn pick_bucket_muy_viejo_dia() {
        let now = 1_000_000_000;
        let start = now - 800 * 86_400;
        assert_eq!(
            crate::range::pick_bucket(start, start + 3_600, now),
            Bucket::Day
        );
    }

    #[test]
    fn tokens_ayuda_lista_los_validos() {
        let a = super::tokens_ayuda();
        assert!(a.contains("hoy") && a.contains("dia:") && a.contains("rango:"));
    }

    #[test]
    fn resolve_incluye_tokens_ayuda_en_el_mensaje_de_error() {
        let err = resolve("banana", &now()).unwrap_err();
        assert!(err.contains("hoy") && err.contains("dia:"));
    }
}
