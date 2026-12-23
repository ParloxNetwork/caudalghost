//! Serie temporal por día LOCAL.
//!
//! El daemon guarda y agrupa en UTC. Si se pinta un día UTC como si fuera local, en
//! Ecuador (UTC-5) cada barra lleva la fecha del día anterior: lo que pasó desde las
//! 19:00 cuenta como «mañana». Por eso el cliente pide un cubo más fino y lo pliega
//! aquí por fecha local, con los mismos cortes que `total dia:…`.

use crate::proto::{Bucket, SeriePoint};
use crate::range::inicio_de_dia;
use crate::retention::{HOUR_RETENTION_SECS, MINUTE_RETENTION_SECS};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::Timestamp;

/// Primer día UTC del que el daemon conserva seguro todas las horas. Deja un día de margen
/// sobre su límite: si la medianoche cae entre esta cuenta y la suya, pediría horas que ya
/// no existen.
pub fn horas_desde(now: i64) -> i64 {
    const DIA: i64 = 86_400;
    (now - HOUR_RETENTION_SECS).div_euclid(DIA) * DIA + DIA
}

/// Cubo que hay que pedir al daemon para poder mostrar `cubo` en la zona `tz`.
///
/// Un día local se arma con horas. En las zonas que no van a la hora en punto (India,
/// Nepal) hacen falta minutos, mientras se conserven. Más atrás de lo que duran las
/// horas solo queda el día UTC.
pub fn cubo_a_pedir(cubo: Bucket, start: i64, end: i64, now: i64, tz: &TimeZone) -> Bucket {
    if cubo != Bucket::Day || start < horas_desde(now) {
        return cubo;
    }
    if start < now - MINUTE_RETENTION_SECS || dias_en_punto(start, end.min(now), tz) {
        Bucket::Hour
    } else {
        Bucket::Minute
    }
}

/// ¿Empiezan en hora UTC exacta todos los días locales de [start, end)?
fn dias_en_punto(start: i64, end: i64, tz: &TimeZone) -> bool {
    let (Some(mut dia), Some(ultimo)) = (fecha_local(start, tz), fecha_local(end, tz)) else {
        return true;
    };
    while dia <= ultimo {
        if inicio_de_dia(dia, tz).is_ok_and(|t| t.rem_euclid(3_600) != 0) {
            return false;
        }
        match dia.tomorrow() {
            Ok(d) => dia = d,
            Err(_) => break,
        }
    }
    true
}

fn fecha_local(ts: i64, tz: &TimeZone) -> Option<Date> {
    let t = Timestamp::from_second(ts).ok()?;
    Some(t.to_zoned_datetime(tz.clone()).date())
}

/// Pliega a días locales los puntos que devolvió el daemon para el cubo `pedido`. Cada
/// punto resultante lleva el primer instante de su día. No pierde ni repite un byte.
pub fn plegar_a_dias(puntos: Vec<SeriePoint>, pedido: Bucket, tz: &TimeZone) -> Vec<SeriePoint> {
    // Un día UTC entero se asigna a la fecha local de su mediodía, que es la del día
    // local que más cubre (el mismo criterio con que el daemon redondea esos cortes).
    let centro = if pedido == Bucket::Day { 43_200 } else { 0 };
    let mut dias: Vec<SeriePoint> = Vec::new();
    for p in puntos {
        let ts = fecha_local(p.ts + centro, tz)
            .and_then(|d| inicio_de_dia(d, tz).ok())
            .unwrap_or(p.ts);
        match dias.last_mut() {
            Some(d) if d.ts == ts => {
                d.rx += p.rx;
                d.tx += p.tx;
            }
            _ => dias.push(SeriePoint { ts, ..p }),
        }
    }
    dias
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::tz;

    const DIA: i64 = 86_400;

    fn ts(s: &str) -> i64 {
        s.parse::<jiff::Timestamp>().unwrap().as_second()
    }
    fn p(s: &str, rx: u64) -> SeriePoint {
        SeriePoint {
            ts: ts(s),
            rx,
            tx: 1,
        }
    }
    fn ecuador() -> TimeZone {
        TimeZone::fixed(tz::offset(-5))
    }
    fn india() -> TimeZone {
        TimeZone::posix("<+0530>-5:30").unwrap()
    }
    fn dias(v: &[SeriePoint]) -> Vec<(i64, u64)> {
        v.iter().map(|x| (x.ts, x.rx)).collect()
    }

    #[test]
    fn lo_de_la_noche_se_queda_en_su_dia() {
        // 20:00 del 12-dic en Ecuador ya es 13-dic en UTC.
        let r = plegar_a_dias(
            vec![
                p("2026-12-12T09:00:00-05:00", 10),
                p("2026-12-12T20:00:00-05:00", 5),
                p("2026-12-13T00:00:00-05:00", 7),
            ],
            Bucket::Hour,
            &ecuador(),
        );
        assert_eq!(
            dias(&r),
            [
                (ts("2026-12-12T00:00:00-05:00"), 15),
                (ts("2026-12-13T00:00:00-05:00"), 7)
            ]
        );
        assert_eq!(r[0].tx, 2);
    }

    #[test]
    fn dias_de_23_y_25_horas_y_sin_medianoche() {
        let eeuu = TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
        let horas = |ini: &str, n: i64| -> Vec<SeriePoint> {
            (0..n)
                .map(|h| SeriePoint {
                    ts: ts(ini) + h * 3_600,
                    rx: 1,
                    tx: 0,
                })
                .collect()
        };
        // Se adelanta el reloj: el 8-mar tiene 23 h. Se atrasa: el 1-nov tiene 25.
        let r = plegar_a_dias(horas("2026-03-08T00:00:00-05:00", 24), Bucket::Hour, &eeuu);
        assert_eq!(r.iter().map(|x| x.rx).collect::<Vec<_>>(), [23, 1]);
        let r = plegar_a_dias(horas("2026-11-01T00:00:00-04:00", 26), Bucket::Hour, &eeuu);
        assert_eq!(r.iter().map(|x| x.rx).collect::<Vec<_>>(), [25, 1]);
        // Chile: el 6-sep empieza a la 01:00, su primer instante.
        let chile = TimeZone::posix("<-04>4<-03>,M9.1.6/24,M4.1.6/24").unwrap();
        let r = plegar_a_dias(
            vec![p("2026-09-06T01:00:00-03:00", 3)],
            Bucket::Hour,
            &chile,
        );
        assert_eq!(dias(&r), [(ts("2026-09-06T01:00:00-03:00"), 3)]);
    }

    #[test]
    fn plegar_no_pierde_ni_repite() {
        for zona in [ecuador(), india(), TimeZone::fixed(tz::offset(13))] {
            let base = ts("2026-06-01T00:00:00Z");
            let puntos: Vec<SeriePoint> = (0..2_000)
                .map(|i| SeriePoint {
                    ts: base + i * 1_800,
                    rx: (i * 37 % 101) as u64,
                    tx: (i % 7) as u64,
                })
                .collect();
            let suma = |v: &[SeriePoint]| v.iter().fold((0, 0), |(r, t), x| (r + x.rx, t + x.tx));
            let antes = suma(&puntos);
            let r = plegar_a_dias(puntos, Bucket::Minute, &zona);
            assert_eq!(suma(&r), antes);
            assert!(
                r.windows(2).all(|w| w[0].ts < w[1].ts),
                "un punto por día, en orden"
            );
        }
    }

    #[test]
    fn un_dia_utc_antiguo_lleva_la_fecha_local_que_mas_cubre() {
        let utc = |s: &str| vec![p(s, 9)];
        // Ecuador y Japón: el mismo día. Tonga (+13): el siguiente.
        for (zona, esperado) in [
            (ecuador(), "2024-03-10T00:00:00-05:00"),
            (TimeZone::fixed(tz::offset(9)), "2024-03-10T00:00:00+09:00"),
            (TimeZone::fixed(tz::offset(13)), "2024-03-11T00:00:00+13:00"),
        ] {
            let r = plegar_a_dias(utc("2024-03-10T00:00:00Z"), Bucket::Day, &zona);
            assert_eq!(dias(&r), [(ts(esperado), 9)]);
        }
    }

    #[test]
    fn pide_lo_mas_grueso_que_permita_cortar_bien_el_dia() {
        let now = ts("2026-12-23T12:00:00-05:00");
        let pide =
            |dias: i64, tz: &TimeZone| cubo_a_pedir(Bucket::Day, now - dias * DIA, now, now, tz);
        assert_eq!(pide(30, &ecuador()), Bucket::Hour);
        assert_eq!(pide(365, &ecuador()), Bucket::Hour);
        assert_eq!(pide(30, &india()), Bucket::Minute);
        assert_eq!(pide(365, &india()), Bucket::Hour); // ya no hay minutos
        assert_eq!(pide(800, &ecuador()), Bucket::Day); // ya no hay horas
        assert_eq!(pide(800, &TimeZone::UTC), Bucket::Day);
        // Los otros cubos no dependen de la zona.
        assert_eq!(
            cubo_a_pedir(Bucket::Hour, 0, now, now, &india()),
            Bucket::Hour
        );
        assert_eq!(
            cubo_a_pedir(Bucket::Minute, 0, now, now, &india()),
            Bucket::Minute
        );
    }
}
