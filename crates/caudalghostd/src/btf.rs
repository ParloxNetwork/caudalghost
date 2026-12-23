//! Lector mínimo de BTF: en qué byte de cada estructura del kernel está cada campo.
//!
//! Las estructuras del kernel cambian entre versiones y según cómo se compiló. El
//! propio kernel publica su forma en `/sys/kernel/btf/vmlinux`: el sensor la lee al
//! arrancar en vez de llevar las posiciones escritas a mano, que en otro kernel darían
//! direcciones falsas sin avisar.

use anyhow::{ensure, Context as _};

const STRUCT: u8 = 4;
const UNION: u8 = 5;

struct Tipo {
    nombre: u32,
    clase: u8,
    /// Los desplazamientos de sus campos van empaquetados con el ancho del bitfield.
    empaquetado: bool,
    campos: usize,
    /// Dónde empiezan sus datos extra (los campos) dentro del archivo.
    extra: usize,
}

pub struct Btf<'a> {
    datos: &'a [u8],
    cadenas: &'a [u8],
    tipos: Vec<Tipo>,
}

impl<'a> Btf<'a> {
    /// Interpreta el contenido de `/sys/kernel/btf/vmlinux`.
    pub fn leer(datos: &'a [u8]) -> anyhow::Result<Self> {
        let u32_en = |i: usize| -> anyhow::Result<u32> {
            let b = datos.get(i..i.saturating_add(4)).context("BTF cortado")?;
            Ok(u32::from_ne_bytes(b.try_into()?))
        };
        ensure!(
            datos.get(..2) == Some(&0xeb9fu16.to_ne_bytes()),
            "no es BTF"
        );
        let cabecera = u32_en(4)? as usize;
        let zona = |desde: usize| -> anyhow::Result<std::ops::Range<usize>> {
            let ini = cabecera.saturating_add(u32_en(desde)? as usize);
            let fin = ini.saturating_add(u32_en(desde + 4)? as usize);
            ensure!(fin <= datos.len(), "BTF cortado");
            Ok(ini..fin)
        };
        let (cuerpo, cadenas) = (zona(8)?, zona(16)?);
        let (mut tipos, mut i) = (Vec::new(), cuerpo.start);
        while i < cuerpo.end {
            let (nombre, info) = (u32_en(i)?, u32_en(i + 4)?);
            let (clase, campos) = ((info >> 24 & 0x1f) as u8, (info & 0xffff) as usize);
            let extra = i + 12;
            // Bytes extra de cada clase de tipo (include/uapi/linux/btf.h).
            i = extra
                + match clase {
                    1 | 14 | 17 => 4, // entero, variable, etiqueta de declaración
                    3 => 12,          // array
                    STRUCT | UNION | 15 | 19 => 12 * campos, // y sección, enum de 64 bits
                    6 | 13 => 8 * campos, // enum, prototipo de función
                    0 | 2 | 7..=12 | 16 | 18 => 0, // punteros, typedef, const, funciones…
                    _ => anyhow::bail!("clase de tipo BTF desconocida: {clase}"),
                };
            tipos.push(Tipo {
                nombre,
                clase,
                empaquetado: info >> 31 == 1,
                campos,
                extra,
            });
        }
        Ok(Self {
            datos,
            cadenas: &datos[cadenas],
            tipos,
        })
    }

    fn es(&self, nombre: u32, buscado: &str) -> bool {
        let resto = self.cadenas.get(nombre as usize..).unwrap_or_default();
        resto
            .strip_prefix(buscado.as_bytes())
            .and_then(|r| r.first())
            == Some(&0)
    }

    /// Busca `campo` en el tipo `id` y en sus anónimos. En bits, desde el inicio de `id`.
    fn buscar(&self, id: usize, campo: &str, hondura: u8) -> Option<u32> {
        // Los tipos se numeran desde 1. El tope corta un BTF roto con ciclos.
        let t = self.tipos.get(id.checked_sub(1)?)?;
        if !matches!(t.clase, STRUCT | UNION) || hondura == 0 {
            return None;
        }
        let datos = self.datos.get(t.extra..t.extra + 12 * t.campos)?;
        datos.as_chunks::<12>().0.iter().find_map(|c| {
            let v = |i: usize| u32::from_ne_bytes([c[i], c[i + 1], c[i + 2], c[i + 3]]);
            let pos = if t.empaquetado {
                v(8) & 0xff_ffff
            } else {
                v(8)
            };
            if self.es(v(0), campo) {
                Some(pos)
            } else if v(0) == 0 {
                pos.checked_add(self.buscar(v(4) as usize, campo, hondura - 1)?)
            } else {
                None
            }
        })
    }

    /// Posición en bytes de `campo` dentro de `struct estructura`. Entra en los structs y
    /// uniones anónimos, que para C son parte del que los contiene.
    pub fn posicion(&self, estructura: &str, campo: &str) -> anyhow::Result<u32> {
        self.tipos
            .iter()
            .enumerate()
            .filter(|(_, t)| t.clase == STRUCT && self.es(t.nombre, estructura))
            .find_map(|(i, _)| self.buscar(i + 1, campo, 8))
            .map(|bits| bits / 8)
            .with_context(|| format!("el kernel no describe {estructura}.{campo} en su BTF"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Escribe un BTF a mano. `tipos`: (nombre, clase, empaquetado, tamaño o tipo, campos),
    /// y cada campo es (nombre, tipo, desplazamiento en bits).
    type Campo = (&'static str, u32, u32);
    fn btf(tipos: &[(&str, u8, bool, u32, &[Campo])]) -> Vec<u8> {
        let (mut cadenas, mut cuerpo) = (vec![0u8], Vec::new());
        let mut cadena = |s: &str| -> u32 {
            if s.is_empty() {
                return 0;
            }
            let i = cadenas.len() as u32;
            cadenas.extend_from_slice(s.as_bytes());
            cadenas.push(0);
            i
        };
        for (nombre, clase, empaquetado, tam, campos) in tipos {
            let info = (*empaquetado as u32) << 31 | (*clase as u32) << 24 | campos.len() as u32;
            for v in [cadena(nombre), info, *tam] {
                cuerpo.extend_from_slice(&v.to_ne_bytes());
            }
            if *clase == 1 {
                cuerpo.extend_from_slice(&[0; 4]); // un entero lleva 4 bytes extra
            }
            for (n, t, d) in *campos {
                for v in [cadena(n), *t, *d] {
                    cuerpo.extend_from_slice(&v.to_ne_bytes());
                }
            }
        }
        let mut b = Vec::new();
        b.extend_from_slice(&0xeb9fu16.to_ne_bytes());
        b.extend_from_slice(&[1, 0]);
        for v in [
            24,
            0,
            cuerpo.len() as u32,
            cuerpo.len() as u32,
            cadenas.len() as u32,
        ] {
            b.extend_from_slice(&v.to_ne_bytes());
        }
        b.extend(cuerpo);
        b.extend(cadenas);
        b
    }

    /// struct sk { int a; union { int b; struct { int c; int d; }; }; int e:4; }
    fn ejemplo() -> Vec<u8> {
        btf(&[
            ("int", 1, false, 4, &[]),
            ("", STRUCT, false, 8, &[("c", 1, 0), ("d", 1, 32)]),
            ("", UNION, false, 8, &[("b", 1, 0), ("", 2, 0)]),
            ("otro", STRUCT, false, 4, &[("a", 1, 0)]),
            (
                "sk",
                STRUCT,
                true,
                16,
                &[("a", 1, 0), ("", 3, 32), ("e", 1, 4 << 24 | 96)],
            ),
        ])
    }

    #[test]
    fn encuentra_campos_directos_anonimos_y_empaquetados() {
        let b = ejemplo();
        let b = Btf::leer(&b).unwrap();
        for (campo, pos) in [("a", 0), ("b", 4), ("c", 4), ("d", 8), ("e", 12)] {
            assert_eq!(b.posicion("sk", campo).unwrap(), pos, "{campo}");
        }
        assert_eq!(b.posicion("otro", "a").unwrap(), 0);
    }

    #[test]
    fn lo_que_no_esta_es_un_error_con_nombre() {
        let b = ejemplo();
        let b = Btf::leer(&b).unwrap();
        let e = b.posicion("sk", "zzz").unwrap_err().to_string();
        assert!(e.contains("sk") && e.contains("zzz"), "{e}");
        assert!(b.posicion("no_existe", "a").is_err());
    }

    #[test]
    fn un_archivo_roto_no_tumba_el_daemon() {
        let bueno = ejemplo();
        for corte in 0..bueno.len() {
            if let Ok(b) = Btf::leer(&bueno[..corte]) {
                let _ = b.posicion("sk", "d");
            }
        }
        for i in 0..bueno.len() {
            for v in [0, 0xff, bueno[i] ^ 0x80] {
                let mut malo = bueno.clone();
                malo[i] = v;
                if let Ok(b) = Btf::leer(&malo) {
                    let _ = b.posicion("sk", "d");
                }
            }
        }
        assert!(Btf::leer(b"").is_err());
    }

    #[test]
    fn el_kernel_de_esta_maquina_tiene_los_campos_del_sensor() {
        let Ok(datos) = std::fs::read("/sys/kernel/btf/vmlinux") else {
            eprintln!("sin BTF en este equipo; prueba omitida");
            return;
        };
        let b = Btf::leer(&datos).unwrap();
        // ABI estable o fijada por diseño: sirven para saber que se lee bien.
        assert_eq!(b.posicion("sock_common", "skc_daddr").unwrap(), 0);
        assert_eq!(b.posicion("msghdr", "msg_name").unwrap(), 0);
        for (s, c) in [
            ("socket", "sk"),
            ("sock", "sk_protocol"),
            ("sk_buff", "network_header"),
        ] {
            assert!(b.posicion(s, c).unwrap() > 0, "{s}.{c}");
        }
    }
}
