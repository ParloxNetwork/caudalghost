//! Daemon de CaudalGhost: registra tráfico por interfaz. Solo observa.
//!
//! La lógica vive en la librería (módulos `pub`) para que los helpers puros
//! sean API pública testeable y reutilizable; `main.rs` es solo el arranque.

pub mod access;
pub mod api;
pub mod appmap;
pub mod btf;
pub mod collector;
pub mod consulta;
pub mod daemon;
pub mod ebpf;
pub mod interno;
pub mod live;
pub mod notify;
pub mod pendiente;
pub mod preflight;
pub mod resolve;
pub mod rollup;
pub mod sensor;
pub mod storage;
pub mod tramos;
pub mod unica;

use clap::Parser;
use live::LiveRing;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Daemon de CaudalGhost: registra tráfico por interfaz. Solo observa.
#[derive(Parser)]
#[command(name = "caudalghostd", version)]
pub struct Opts {
    /// Ruta de la base SQLite (default: XDG data)
    #[arg(long)]
    pub db: Option<PathBuf>,
    /// Ruta del socket Unix (default: XDG runtime)
    #[arg(long)]
    pub socket: Option<PathBuf>,
    /// Raíz de sysfs para tests (no usar en producción)
    #[arg(long, default_value = "/sys/class/net", hide = true)]
    pub sysfs: PathBuf,
    /// Segundos entre muestras
    #[arg(long, default_value_t = 1)]
    pub interval_secs: u64,
    /// Desactiva eBPF (modo solo-interfaz)
    #[arg(long)]
    pub no_ebpf: bool,
    /// Cuenta también lo que no sale del equipo (solo para scripts/probar-sensor.py)
    #[arg(long, hide = true)]
    pub contar_interno: bool,
    /// No conceder acceso al socket por UID a los usuarios con sesión activa;
    /// el socket queda solo bajo el grupo `caudalghost` (que el admin concede).
    /// Recomendado en la edición SERVIDOR multiusuario para no exponer los flujos
    /// de toda la máquina a cualquier usuario logueado. También: env
    /// `CAUDALGHOST_ACL_ACTIVE_USERS=0`. Default: conceder (flujo de escritorio).
    #[arg(long)]
    pub no_acl_active_users: bool,
}

pub fn run(opts: Opts) -> anyhow::Result<()> {
    let db_path = opts
        .db
        .unwrap_or_else(caudalghost_core::paths::resolve_db_path);
    let socket_path = opts
        .socket
        .unwrap_or_else(caudalghost_core::paths::resolve_client_socket);
    if let Some(p) = db_path.parent() {
        std::fs::create_dir_all(p)?;
    }

    // Validación de requisitos: avisa honesto, NO aborta (el daemon degrada).
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .and_then(|s| preflight::parse_kernel_version(s.trim()));
    for w in preflight::preflight_warnings(
        kernel,
        preflight::path_present(std::path::Path::new("/sys/kernel/btf/vmlinux")),
        preflight::path_present(std::path::Path::new("/run/systemd/system")),
    ) {
        eprintln!("caudalghostd: aviso de requisitos — {w}");
    }

    // Antes de tocar nada: hasta que el proceso termine, la base es de este daemon.
    let _reserva = unica::reservar(&db_path)?;
    let ring = Arc::new(Mutex::new(LiveRing::new(3600)));
    let pendiente = Arc::new(Mutex::new(pendiente::Pendiente::default()));
    let mut d = daemon::Daemon::abrir(&db_path, ring.clone(), pendiente.clone())?;

    let mut sensor = if opts.no_ebpf {
        eprintln!("caudalghostd: eBPF desactivado por --no-ebpf (modo solo-interfaz)");
        None
    } else {
        match sensor::Sensor::arrancar(opts.contar_interno) {
            Ok(s) => {
                eprintln!("caudalghostd: eBPF activo (atribución por app)");
                Some(s)
            }
            Err(e) => {
                eprintln!(
                    "caudalghostd: eBPF no disponible ({e:#}); modo solo-interfaz. \
                     Ejecuta con privilegios (CAP_BPF+CAP_PERFMON o root) para atribución por app."
                );
                None
            }
        }
    };
    let ebpf_active = sensor.is_some();

    // Enlaza el socket ANTES de señalar readiness, para que ningún cliente
    // corra una carrera contra un socket que aún no escucha.
    let listener = api::bind(&socket_path)?;
    // Acceso sin re-login (D11): concede el socket a los usuarios logueados por
    // UID. Si no hay logind o falla el ACL, se degrada al grupo (no aborta).
    // Política configurable (H-1): por defecto se conceden los UIDs activos
    // (escritorio); con --no-acl-active-users / CAUDALGHOST_ACL_ACTIVE_USERS=0
    // no se concede a nadie por UID (acceso solo por grupo) — para servidor.
    let grant_active = access::grant_active_users(
        opts.no_acl_active_users,
        std::env::var(access::ENV_ACL_ACTIVE).ok().as_deref(),
    );
    if grant_active {
        // Transparencia/aviso: en servidor multiusuario esto expone la telemetría
        // a cualquier usuario con sesión; el log apunta al interruptor para apagarlo.
        eprintln!(
            "caudalghostd: acceso por-UID ACTIVADO — los usuarios con sesión iniciada en esta \
             máquina pueden consultar la telemetría de red de todo el host. En servidores \
             multiusuario desactívalo con CAUDALGHOST_ACL_ACTIVE_USERS=0."
        );
    } else {
        eprintln!(
            "caudalghostd: acceso por-UID desactivado; el socket solo lo concede el grupo caudalghost."
        );
    }
    let mut acl_failing = false;
    let startup_uids = if grant_active {
        access::active_user_uids()
    } else {
        Vec::new()
    };
    if let Err(e) = access::sync_socket_acl(&socket_path, &startup_uids) {
        eprintln!("caudalghostd: ACL del socket no aplicado ({e}); se usa el grupo caudalghost.");
        acl_failing = true;
    }
    {
        let estado = api::Estado {
            ring,
            pendiente,
            db: db_path.clone(),
            ebpf: ebpf_active,
        };
        std::thread::spawn(move || {
            if let Err(e) = api::serve(listener, estado) {
                eprintln!("caudalghostd: servidor API caído: {e}");
            }
        });
    }

    let stop = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, stop.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, stop.clone())?;

    eprintln!(
        "caudalghostd v{}: db={} socket={} ebpf={}",
        env!("CARGO_PKG_VERSION"),
        db_path.display(),
        socket_path.display(),
        ebpf_active,
    );

    // systemd: base abierta + eBPF intentado + socket escuchando → READY=1.
    notify::ready();

    // Watchdog opcional: latido a la mitad de WatchdogSec si systemd lo activó.
    let wd_interval = notify::watchdog_ping_interval();
    let mut last_wd = std::time::Instant::now();
    // Refresco del ACL cada ~5 s (capta logins/logouts nuevos).
    let acl_every = Duration::from_secs(5);
    let mut last_acl = std::time::Instant::now();
    let mut sensor_fallando = false;

    while !stop.load(Ordering::Relaxed) {
        match collector::read_counters(&opts.sysfs) {
            Ok(counters) => {
                let ifaces: Vec<&str> = counters.iter().map(|c| c.iface.as_str()).collect();
                let leido = sensor.as_mut().map(|s| s.paso(&opts.sysfs, &ifaces));
                d.tick(counters, api::epoch_now());
                match leido {
                    Some(Ok(Some(reparto))) => {
                        d.ingerir(reparto);
                        sensor_fallando = false;
                    }
                    // Lo no leído sigue en el sensor: se recoge cuando se pueda.
                    Some(Err(e)) if !sensor_fallando => {
                        eprintln!("caudalghostd: no pude leer el sensor ({e:#}); lo reintento");
                        sensor_fallando = true;
                    }
                    _ => {}
                }
            }
            Err(e) => eprintln!("caudalghostd: error leyendo sysfs: {e}"),
        }
        // Latido del watchdog si toca.
        if let Some(iv) = wd_interval {
            if last_wd.elapsed() >= iv {
                notify::watchdog_ping();
                last_wd = std::time::Instant::now();
            }
        }
        // Refresco del ACL: capta logins/logouts sin reiniciar el daemon.
        if last_acl.elapsed() >= acl_every {
            let uids = if grant_active {
                access::active_user_uids()
            } else {
                Vec::new()
            };
            match access::sync_socket_acl(&socket_path, &uids) {
                Ok(()) => acl_failing = false,
                Err(e) => {
                    if !acl_failing {
                        eprintln!(
                            "caudalghostd: refresco de ACL falló ({e}); se usa el grupo caudalghost \
                             (no se repetirá hasta que cambie)."
                        );
                        acl_failing = true;
                    }
                }
            }
            last_acl = std::time::Instant::now();
        }
        std::thread::sleep(Duration::from_secs(opts.interval_secs));
    }
    notify::stopping(); // STOPPING=1 antes del flush final
    match sensor.as_mut().map(|s| s.ultimo()) {
        Some(Ok(reparto)) => d.ingerir(reparto),
        Some(Err(e)) => eprintln!("caudalghostd: error leyendo el sensor al apagar: {e:#}"),
        None => {}
    }
    let _ = std::fs::remove_file(&socket_path);
    d.terminar() // no perder el minuto en curso al apagar
}
