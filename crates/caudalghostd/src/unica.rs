//! Un solo daemon por base: dos a la vez guardarían el mismo tráfico dos veces.

use anyhow::Context as _;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Reserva la base para este proceso mientras exista lo que devuelve (el sistema la suelta
/// solo, aunque el proceso muera de golpe). Falla si ya la tiene otro.
pub fn reservar(db: &Path) -> anyhow::Result<File> {
    let mut ruta = camino_real(db).into_os_string();
    ruta.push(".lock");
    let ruta = PathBuf::from(ruta);
    let archivo = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&ruta)
        .or_else(|e| match e.kind() {
            // Lo creó otro usuario (una prueba con sudo): para reservarlo basta con leerlo.
            ErrorKind::PermissionDenied => File::open(&ruta),
            _ => Err(e),
        })
        .with_context(|| format!("no pude abrir {}", ruta.display()))?;
    match archivo.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => anyhow::bail!(
            "ya hay un CaudalGhost en marcha con la base {}; dos a la vez contarían todo doble",
            db.display()
        ),
        // Un sistema de archivos sin candados: no es motivo para no medir.
        Err(TryLockError::Error(e)) => eprintln!(
            "caudalghostd: aviso — no pude comprobar si hay otro CaudalGhost con esta base ({e})"
        ),
    }
    Ok(archivo)
}

/// La misma base por dos caminos (un enlace) es la misma base. Si aún no existe, cuenta el de
/// su carpeta.
fn camino_real(db: &Path) -> PathBuf {
    db.canonicalize()
        .or_else(|e| match (db.parent(), db.file_name()) {
            (Some(carpeta), Some(nombre)) => Ok(carpeta.canonicalize()?.join(nombre)),
            _ => Err(e),
        })
        .unwrap_or_else(|_| db.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn el_segundo_daemon_no_arranca_con_la_misma_base() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("c.db");
        let primero = reservar(&db).unwrap();
        let e = reservar(&db).unwrap_err().to_string();
        assert!(e.contains("ya hay un CaudalGhost"), "{e}");
        assert!(reservar(&dir.path().join("otra.db")).is_ok());
        // Tampoco por otro camino.
        std::fs::write(&db, b"").unwrap();
        let enlace = dir.path().join("enlace.db");
        std::os::unix::fs::symlink(&db, &enlace).unwrap();
        assert!(reservar(&enlace).is_err());
        let carpeta = dir.path().join("carpeta");
        std::os::unix::fs::symlink(dir.path(), &carpeta).unwrap();
        assert!(reservar(&carpeta.join("c.db")).is_err());
        let nueva = reservar(&carpeta.join("nueva.db")).unwrap(); // aún no existe
        assert!(reservar(&dir.path().join("nueva.db")).is_err());
        drop(nueva);
        drop(primero); // termina, aunque sea de golpe
        assert!(reservar(&db).is_ok(), "el archivo que queda no estorba");
    }

    #[test]
    fn vale_aunque_el_candado_sea_de_otro_usuario() {
        let dir = tempfile::tempdir().unwrap();
        let candado = dir.path().join("c.db.lock");
        std::fs::write(&candado, b"").unwrap();
        std::fs::set_permissions(&candado, std::fs::Permissions::from_mode(0o444)).unwrap();
        let primero = reservar(&dir.path().join("c.db")).unwrap();
        assert!(reservar(&dir.path().join("c.db")).is_err());
        drop(primero);
    }
}
