use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Tope de longitud (en chars) de una etiqueta de aplicación. Un proceso local
/// puede fijar su `comm` o disponer su cgroup con bytes arbitrarios; la etiqueta
/// se guarda en SQLite y se pinta en la TUI/GUI, así que la acotamos y saneamos.
const MAX_APP_LABEL: usize = 128;

/// Sanea una etiqueta de app: elimina caracteres de control y recorta a
/// `MAX_APP_LABEL` chars. Evita bloat de BD e inyección de control en la UI.
fn sanitize_label(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(MAX_APP_LABEL)
        .collect()
}

/// Extrae el identificador de aplicación de una línea de cgroup v2 (`0::/...`).
/// Reconoce scopes de escritorio (app-*.scope), Flatpak, Snap y services.
pub fn app_from_cgroup(line: &str) -> Option<String> {
    let path = line.strip_prefix("0::")?;
    let last = path.rsplit('/').next()?;
    let label = if let Some(rest) = last.strip_prefix("app-flatpak-") {
        clean_app_unit(rest)
    } else if let Some(rest) = last.strip_prefix("app-") {
        clean_app_unit(rest)
    } else if let Some(rest) = last.strip_prefix("snap.") {
        rest.split('.').next().unwrap_or("").to_string()
    } else {
        last.strip_suffix(".service")?.to_string()
    };
    // Casos límite que producen etiqueta vacía ('app-.scope', 'snap.', '.service'
    // exacto): no son una app real. Devolver None (cae a comm/(desconocido)) en
    // vez de mezclar el tráfico de procesos distintos bajo la clave "".
    if label.is_empty() {
        None
    } else {
        Some(label)
    }
}

/// Limpia un nombre de unidad systemd ya sin el prefijo app-/app-flatpak-:
/// corta la instancia de templates (@...), quita .scope/.service, y para
/// scopes quita el sufijo aleatorio -<alfanum>. Decodifica escapes \x2d.
fn clean_app_unit(s: &str) -> String {
    if let Some(i) = s.find('@') {
        // template app-<id>@<instancia>.service → el id es lo anterior al @
        return unescape_systemd(&s[..i]);
    }
    if let Some(body) = s.strip_suffix(".scope") {
        return unescape_systemd(strip_random_suffix(body));
    }
    if let Some(body) = s.strip_suffix(".service") {
        // service sin instancia: el nombre es exacto, NO recortar guiones
        return unescape_systemd(body);
    }
    unescape_systemd(strip_random_suffix(s))
}

/// Sufijo -<alfanum> que systemd añade a los scopes de escritorio.
/// Limitación conocida: un id que termine legítimamente así se recorta de más.
fn strip_random_suffix(s: &str) -> &str {
    match s.rfind('-') {
        Some(i)
            if !s[i + 1..].is_empty() && s[i + 1..].chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            &s[..i]
        }
        _ => s,
    }
}

/// systemd escapa '-' como \x2d en nombres de unidad.
fn unescape_systemd(s: &str) -> String {
    s.replace("\\x2d", "-")
}

/// Etiqueta del tráfico que mueve el propio kernel (p. ej. un disco de red).
pub const KERNEL: &str = "(kernel)";

/// Etiqueta de lo que no se pudo atribuir.
pub const DESCONOCIDO: &str = "(desconocido)";

/// Resuelve un tgid leyendo /proc: su cgroup y, si no dice la app, su `comm`. `None` si el
/// proceso ya no está.
pub fn resolve_app(proc_root: &Path, tgid: u32) -> Option<String> {
    let base = proc_root.join(tgid.to_string());
    if let Ok(cg) = std::fs::read_to_string(base.join("cgroup")) {
        for line in cg.lines() {
            // En el cgroup raíz solo viven los hilos del kernel. Mueven datos (un disco de
            // red NFS o SMB), con nombres que cambian: van todos juntos.
            if line == "0::/" {
                return Some(KERNEL.to_string());
            }
            if let Some(app) = app_from_cgroup(line) {
                return Some(sanitize_label(&app));
            }
        }
    }
    if let Ok(comm) = std::fs::read_to_string(base.join("comm")) {
        let c = comm.trim();
        if !c.is_empty() {
            return Some(sanitize_label(c));
        }
    }
    None
}

/// Caché tgid→app: resuelve una vez por proceso y olvida los que ya no aparecen.
#[derive(Default)]
pub struct AppCache {
    map: HashMap<u32, String>,
}

impl AppCache {
    /// App de un proceso. `respaldo` da el nombre con que lo vio el kernel, por si ya no
    /// está en /proc.
    pub fn get(
        &mut self,
        proc_root: &Path,
        tgid: u32,
        respaldo: impl FnOnce() -> Option<String>,
    ) -> String {
        self.map
            .entry(tgid)
            .or_insert_with(|| {
                resolve_app(proc_root, tgid)
                    .or_else(|| {
                        respaldo()
                            .map(|n| sanitize_label(&n))
                            .filter(|n| !n.is_empty())
                    })
                    .unwrap_or_else(|| DESCONOCIDO.to_string())
            })
            .clone()
    }

    /// Conserva solo los tgids vistos en el último drenado (evita crecer sin límite).
    pub fn retain(&mut self, live: &HashSet<u32>) {
        self.map.retain(|k, _| live.contains(k));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_label_quita_control_chars_y_recorta() {
        // Limpio se mantiene.
        assert_eq!(sanitize_label("firefox"), "firefox");
        // Control chars (ESC, newline, NUL) eliminados; el resto se conserva.
        assert_eq!(sanitize_label("fire\x1b[31mfox\n"), "fire[31mfox");
        assert_eq!(sanitize_label("ab\0cd"), "abcd");
        // Tope de longitud.
        let largo = "a".repeat(500);
        assert_eq!(sanitize_label(&largo).chars().count(), MAX_APP_LABEL);
    }

    #[test]
    fn resolve_app_recorta_etiqueta_larguisima_de_cgroup() {
        let largo = "a".repeat(300);
        let cg = format!("0::/user.slice/app.slice/app-{largo}.scope");
        let d = fake_proc(30, Some(&cg), None);
        let got = resolve_app(d.path(), 30).unwrap();
        assert!(
            got.chars().count() <= MAX_APP_LABEL,
            "etiqueta sin recortar: {} chars",
            got.chars().count()
        );
    }

    #[test]
    fn resolve_app_sanea_comm_con_control_chars() {
        // comm con un newline incrustado (un proceso puede fijar su comm).
        let d = fake_proc(31, None, Some("evil\x1bhack"));
        let got = resolve_app(d.path(), 31).unwrap();
        assert!(
            !got.chars().any(|c| c.is_control()),
            "quedó un control char: {got:?}"
        );
    }

    #[test]
    fn parsea_scopes_de_escritorio() {
        assert_eq!(
            app_from_cgroup("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.mozilla.firefox-3422.scope"),
            Some("org.mozilla.firefox".into())
        );
        assert_eq!(
            app_from_cgroup("0::/user.slice/.../app.slice/app-konsole-91.scope"),
            Some("konsole".into())
        );
    }

    #[test]
    fn parsea_flatpak_snap_y_services() {
        assert_eq!(
            app_from_cgroup("0::/user.slice/.../app-flatpak-com.spotify.Client-22.scope"),
            Some("com.spotify.Client".into())
        );
        assert_eq!(
            app_from_cgroup("0::/system.slice/snap.firefox.firefox-a1b2.scope"),
            Some("firefox".into())
        );
        assert_eq!(
            app_from_cgroup("0::/system.slice/tailscaled.service"),
            Some("tailscaled".into())
        );
    }

    /// `app_from_cgroup` parsea rutas de cgroup (semi-no-confiable: un proceso
    /// puede disponer su cgroup). Es pura; ante entradas raras NUNCA debe
    /// paniquear ni colgarse. Red de regresión; el fuzzing vive en `fuzz/`.
    #[test]
    fn app_from_cgroup_no_paniquea_con_entradas_raras() {
        let gigante = format!("0::/app-{}.scope", "a".repeat(10_000));
        let casos: Vec<String> = vec![
            "".into(),
            "0::".into(),
            "0::/".into(),
            "0:://////".into(),
            "0::/app-".into(),
            "0::/snap.".into(),
            "0::/.service".into(),
            "0::/app-flatpak-.scope".into(),
            "0::/app-@.service".into(),
            "0::/app-a@b@c-1d.scope".into(),
            "0::/app-\\x2d\\x2d.scope".into(),
            "0::/💥.service".into(),
            "0::/app-\u{0}\u{1b}.scope".into(),
            "sin-prefijo-0::".into(),
            gigante,
        ];
        for c in &casos {
            let _ = super::app_from_cgroup(c); // no debe paniquear
        }
    }

    /// Casos límite que antes producían `Some("")` (mezclando tráfico de procesos
    /// distintos bajo la clave vacía) ahora devuelven `None` → caen a
    /// comm/(desconocido). Preserva la pureza de la función.
    #[test]
    fn cgroup_sin_nombre_no_produce_etiqueta_vacia() {
        assert_eq!(app_from_cgroup("0::/user.slice/app.slice/app-.scope"), None);
        assert_eq!(app_from_cgroup("0::/system.slice/.service"), None);
        assert_eq!(app_from_cgroup("0::/system.slice/snap."), None);
        // Control: un scope con nombre real sigue resolviendo bien.
        assert_eq!(
            app_from_cgroup("0::/user.slice/app.slice/app-code-1a2b.scope"),
            Some("code".into())
        );
    }

    #[test]
    fn cgroup_irreconocible_da_none() {
        assert_eq!(
            app_from_cgroup("0::/user.slice/user-1000.slice/session-2.scope"),
            None
        );
        assert_eq!(app_from_cgroup(""), None);
    }

    /// /proc falso: <root>/<pid>/cgroup y <root>/<pid>/comm
    fn fake_proc(pid: u32, cgroup: Option<&str>, comm: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(pid.to_string());
        std::fs::create_dir_all(&p).unwrap();
        if let Some(c) = cgroup {
            std::fs::write(p.join("cgroup"), format!("{c}\n")).unwrap();
        }
        if let Some(c) = comm {
            std::fs::write(p.join("comm"), format!("{c}\n")).unwrap();
        }
        dir
    }

    #[test]
    fn resolve_usa_cgroup_luego_comm_luego_desconocido() {
        let d = fake_proc(
            10,
            Some("0::/user.slice/app.slice/app-firefox-1.scope"),
            Some("firefox-bin"),
        );
        assert_eq!(resolve_app(d.path(), 10).as_deref(), Some("firefox"));
        let d = fake_proc(11, Some("0::/user.slice/session-2.scope"), Some("curl"));
        assert_eq!(resolve_app(d.path(), 11).as_deref(), Some("curl"));
        let d = fake_proc(12, None, None); // proceso ya muerto
        assert_eq!(resolve_app(d.path(), 12), None);
    }

    #[test]
    fn un_proceso_que_ya_termino_sale_con_el_nombre_que_vio_el_kernel() {
        let d = tempfile::tempdir().unwrap();
        let mut cache = AppCache::default();
        assert_eq!(cache.get(d.path(), 7, || Some("curl\x1b".into())), "curl"); // saneado
        assert_eq!(cache.get(d.path(), 7, || None), "curl"); // y recordado
        assert_eq!(cache.get(d.path(), 8, || None), DESCONOCIDO);
        // Si está en /proc, manda /proc: `comm` puede ser el nombre de un hilo.
        let d = fake_proc(9, Some("0::/x/app-kate-5.scope"), Some("kate"));
        assert_eq!(cache.get(d.path(), 9, || Some("hilo".into())), "kate");
    }

    #[test]
    fn los_hilos_del_kernel_van_juntos() {
        // Un disco de red (NFS, SMB) lo mueven hilos `kworker/u16:3-rpciod` cambiantes.
        let d = fake_proc(20, Some("0::/"), Some("kworker/u16:3-rpciod"));
        assert_eq!(resolve_app(d.path(), 20).as_deref(), Some("(kernel)"));
    }

    #[test]
    fn parsea_services_template_con_instancia() {
        assert_eq!(
            app_from_cgroup("0::/user.slice/.../app-code@e23928efc5ab41bf.service"),
            Some("code".into())
        );
        assert_eq!(
            app_from_cgroup("0::/user.slice/.../app-dropbox@autostart.service"),
            Some("dropbox".into())
        );
        assert_eq!(
            app_from_cgroup(r"0::/user.slice/.../app-google\x2dchrome@ce30d1.service"),
            Some("google-chrome".into())
        );
        assert_eq!(
            app_from_cgroup("0::/user.slice/.../app-flameshot.service"),
            Some("flameshot".into())
        );
    }

    #[test]
    fn cache_resuelve_una_vez_y_olvida_pids_ausentes() {
        let d = fake_proc(20, Some("0::/x/app-kate-5.scope"), None);
        let mut cache = AppCache::default();
        assert_eq!(cache.get(d.path(), 20, || None), "kate");
        // aunque el proceso desaparezca, la caché responde
        std::fs::remove_dir_all(d.path().join("20")).unwrap();
        assert_eq!(cache.get(d.path(), 20, || None), "kate");
        // retain solo conserva los tgids vivos del último drenado
        cache.retain(&HashSet::from([99]));
        assert_eq!(cache.get(d.path(), 20, || None), "(desconocido)"); // ya sin /proc ni caché
    }
}
