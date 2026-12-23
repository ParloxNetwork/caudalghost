//! Validación de requisitos para la atribución por app (eBPF). Comprobaciones
//! baratas con avisos honestos; el daemon NO aborta — degrada a solo-interfaz.

use std::path::Path;

/// Parsea la *release* del kernel ("7.0.0-22-generic", "6.8.0-91") → (major, minor).
pub fn parse_kernel_version(uname_release: &str) -> Option<(u32, u32)> {
    let mut it = uname_release.split(['.', '-']);
    let major = it.next()?.parse().ok()?;
    let minor = it.next()?.parse().ok()?;
    Some((major, minor))
}

/// ¿Tiene el kernel los puntos donde se mide el tráfico de cada app? (`sock_send_length` y
/// `sock_recv_length`, desde 6.3)
pub fn kernel_mide_por_app(major: u32, minor: u32) -> bool {
    (major, minor) >= (6, 3)
}

/// ¿Existe la ruta? (para BTF `/sys/kernel/btf/vmlinux` y systemd `/run/systemd/system`).
pub fn path_present(p: &Path) -> bool {
    p.exists()
}

/// Reúne los avisos de requisitos para loguear al arrancar (no aborta).
pub fn preflight_warnings(kernel: Option<(u32, u32)>, btf: bool, systemd: bool) -> Vec<String> {
    let mut w = Vec::new();
    match kernel {
        Some((maj, min)) if !kernel_mide_por_app(maj, min) => w.push(format!(
            "kernel {maj}.{min} < 6.3: no ofrece dónde medir el tráfico de cada app; \
             solo habrá totales por interfaz."
        )),
        None => w.push("no pude leer la versión del kernel.".to_string()),
        _ => {}
    }
    if !btf {
        w.push(
            "falta el BTF del kernel (/sys/kernel/btf/vmlinux): \
             la atribución por app (eBPF) no estará disponible."
                .to_string(),
        );
    }
    if !systemd {
        w.push(
            "systemd no detectado: la instalación como servicio no aplica; \
             usa el arranque manual."
                .to_string(),
        );
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsea_version_de_kernel() {
        assert_eq!(parse_kernel_version("7.0.0-22-generic"), Some((7, 0)));
        assert_eq!(parse_kernel_version("6.8.0-91"), Some((6, 8)));
        assert_eq!(parse_kernel_version("5.15.0"), Some((5, 15)));
        assert_eq!(parse_kernel_version("basura"), None);
    }

    #[test]
    fn se_mide_por_app_desde_6_3() {
        assert!(kernel_mide_por_app(7, 0));
        assert!(kernel_mide_por_app(6, 3));
        assert!(!kernel_mide_por_app(6, 2));
        assert!(!kernel_mide_por_app(5, 15));
    }

    #[test]
    fn detecta_presencia_de_fichero() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("vmlinux");
        assert!(!path_present(&f));
        std::fs::write(&f, b"x").unwrap();
        assert!(path_present(&f));
    }

    #[test]
    fn warnings_kernel_viejo_y_sin_btf() {
        let w = preflight_warnings(Some((6, 2)), false, true);
        assert_eq!(w.len(), 2);
        assert!(w[0].contains("6.2"));
        assert!(w[1].contains("BTF"));
        assert!(preflight_warnings(Some((7, 0)), true, true).is_empty());
        assert!(preflight_warnings(None, true, false).len() == 2);
    }
}
