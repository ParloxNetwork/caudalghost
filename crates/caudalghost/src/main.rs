mod client;
mod live;
mod render;

use caudalghost_core::iface::{Clase, Clases};
use caudalghost_core::proto::{Bucket, Request, Response};
use caudalghost_core::range;
use clap::{CommandFactory, Parser, Subcommand};
use render::Formato;
use std::io::IsTerminal;
use std::path::PathBuf;

/// CaudalGhost — monitor de uso de red. Cliente de consulta.
#[derive(Parser)]
#[command(
    name = "caudalghost",
    version = long_version(),
    author = "Parlox Network <jonathan@parlox.net>",
    after_help = "Ejemplos:\n  \
                  caudalghost total hoy -o csv\n  \
                  caudalghost top 7d -n 10\n  \
                  caudalghost hosts hoy --app firefox -u bits"
)]
struct Cli {
    /// Socket del daemon (default: XDG runtime)
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

/// Flags de salida (`-o/-u/--json/-q/--no-color`), aplanados **solo** en los
/// subcommandos de datos (`ping/now/total/top/hosts`). `live` no los lleva:
/// la TUI los ignora y no tiene sentido listarlos en su `--help`.
#[derive(clap::Args, Clone)]
struct OpcionesSalida {
    /// Formato de salida
    #[arg(short = 'o', long, value_enum, default_value_t = Formato::Table)]
    output: Formato,
    /// Unidades para las tasas/tamaños en las tablas
    #[arg(short = 'u', long, value_enum, default_value_t = render::UnitMode::Binary)]
    units: render::UnitMode,
    /// Salida JSON cruda (para scripts y widgets). Alias de -o json.
    #[arg(long)]
    json: bool,
    /// Omite título/decoración: solo datos
    #[arg(short = 'q', long)]
    quiet: bool,
    /// Desactiva color (también respeta NO_COLOR)
    #[arg(long)]
    no_color: bool,
    /// Proyección de columnas para csv/json/ndjson (coma-separadas). Válidas: las de la cabecera del comando.
    #[arg(long, value_name = "a,b,c", value_delimiter = ',')]
    fields: Vec<String>,
    /// Refresca la salida cada `--interval` s hasta Ctrl-C (solo -o table).
    #[arg(long)]
    watch: bool,
    /// Segundos entre refrescos con --watch.
    #[arg(long, value_name = "SECS", default_value_t = 2)]
    interval: u64,
    /// Ordena por columna (nombre de cabecera): app/host/interfaz, rx, tx, total. Desc por defecto.
    #[arg(long, value_name = "CAMPO")]
    sort: Option<String>,
    /// Invierte el orden (ascendente); solo/con --sort. No aplica a serie/ping.
    #[arg(long, short = 'r')]
    reverse: bool,
    /// Omite la cabecera en -o csv
    #[arg(long)]
    no_header: bool,
}

impl OpcionesSalida {
    /// Formato efectivo: `--json` fuerza `-o json` (alias retro-compatible).
    fn formato(&self) -> Formato {
        if self.json {
            Formato::Json
        } else {
            self.output
        }
    }

    /// Color habilitado: ni `--no-color`, ni `NO_COLOR` en el entorno, y stdout es TTY.
    fn color(&self) -> bool {
        if self.no_color || std::env::var_os("NO_COLOR").is_some() {
            return false;
        }
        std::io::stdout().is_terminal()
    }
}

impl Cli {
    /// Opciones de salida del subcomando activo (`None` para `Live`, que no
    /// las lleva).
    fn salida(&self) -> Option<&OpcionesSalida> {
        match &self.cmd {
            Cmd::Ping { salida } => Some(salida),
            Cmd::Now { salida, .. } => Some(salida),
            Cmd::Total { salida, .. } => Some(salida),
            Cmd::Top { salida, .. } => Some(salida),
            Cmd::Hosts { salida, .. } => Some(salida),
            Cmd::Serie { salida, .. } => Some(salida),
            Cmd::Live { .. } | Cmd::Completions { .. } | Cmd::Man => None,
        }
    }

    /// Formato efectivo del subcomando activo; `Table` por defecto si no
    /// lleva `OpcionesSalida` (p.ej. `live`, que no lo usa para render de datos).
    fn formato(&self) -> Formato {
        self.salida().map(|s| s.formato()).unwrap_or(Formato::Table)
    }

    /// Unidades del subcomando activo (default `Binary` si no aplica).
    fn units(&self) -> render::UnitMode {
        self.salida()
            .map(|s| s.units)
            .unwrap_or(render::UnitMode::Binary)
    }

    /// `--quiet` del subcomando activo (default `false` si no aplica).
    fn quiet(&self) -> bool {
        self.salida().map(|s| s.quiet).unwrap_or(false)
    }

    /// Color habilitado del subcomando activo (default: color de terminal
    /// si no aplica `OpcionesSalida`).
    fn color(&self) -> bool {
        self.salida().map(|s| s.color()).unwrap_or_else(|| {
            std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal()
        })
    }
}

/// Error de salida clasificado: determina el exit code y, si la salida
/// pedida es JSON, se re-emite como `{"error":{"kind":"...","message":"..."}}`
/// en vez de un `panic`/mensaje crudo de Rust.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SalidaError {
    /// Uso incorrecto de flags/argumentos (normalmente ya lo ataja clap, que
    /// sale con su propio exit 2 antes de llegar aquí; se conserva en el
    /// enum para que el contrato de exit codes esté completo y disponible a
    /// futuras validaciones manuales de uso).
    #[allow(dead_code)]
    Uso,
    /// El daemon no responde: socket no encontrado, sin permiso, etc.
    /// Lleva el mensaje accionable ya construido por `caudalghost_core::client`.
    DaemonInalcanzable(String),
    /// El daemon respondió `Response::Error { message }`.
    ErrorNegocio(String),
    /// Rango/argumento temporal inválido (`range::resolve` falló).
    RangoInvalido(String),
    /// Cualquier otro fallo no clasificado.
    Otro(String),
}

impl SalidaError {
    /// Exit code por tipo: 2 uso, 3 daemon inalcanzable, 4 error de negocio,
    /// 5 rango inválido, 1 cualquier otro.
    fn exit_code(&self) -> i32 {
        match self {
            SalidaError::Uso => 2,
            SalidaError::DaemonInalcanzable(_) => 3,
            SalidaError::ErrorNegocio(_) => 4,
            SalidaError::RangoInvalido(_) => 5,
            SalidaError::Otro(_) => 1,
        }
    }

    /// Etiqueta corta estable para el campo `"kind"` del JSON de error.
    fn kind(&self) -> &'static str {
        match self {
            SalidaError::Uso => "uso",
            SalidaError::DaemonInalcanzable(_) => "daemon_inalcanzable",
            SalidaError::ErrorNegocio(_) => "error_negocio",
            SalidaError::RangoInvalido(_) => "rango_invalido",
            SalidaError::Otro(_) => "otro",
        }
    }

    /// Mensaje humano (sin comillas JSON) para la salida por defecto (no-JSON).
    fn mensaje_humano(&self) -> String {
        match self {
            SalidaError::Uso => "uso inválido".to_string(),
            SalidaError::DaemonInalcanzable(m)
            | SalidaError::ErrorNegocio(m)
            | SalidaError::RangoInvalido(m)
            | SalidaError::Otro(m) => m.clone(),
        }
    }

    #[cfg(test)]
    fn daemon_inalcanzable_de_prueba() -> Self {
        SalidaError::DaemonInalcanzable("daemon inalcanzable".to_string())
    }

    /// Representación JSON de una línea: `{"error":{"kind":"...","message":"..."}}`.
    fn a_json(&self) -> String {
        serde_json::to_string(&serde_json::json!({
            "error": {
                "kind": self.kind(),
                "message": self.mensaje_humano(),
            }
        }))
        .unwrap_or_else(|_| "{\"error\":{\"kind\":\"otro\",\"message\":\"error\"}}".to_string())
    }
}

impl std::fmt::Display for SalidaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.mensaje_humano())
    }
}

/// Clasifica el fallo de `client::call` (fallo de conexión al socket) usando
/// `caudalghost_core::client::ConexionError` cuando está disponible en la
/// cadena de causas; cualquier otro fallo (I/O de la petición, etc.) cae en
/// `SalidaError::Otro`.
fn clasifica_error_conexion(e: anyhow::Error) -> SalidaError {
    use caudalghost_core::client::ConexionError;
    if e.downcast_ref::<ConexionError>().is_some() {
        SalidaError::DaemonInalcanzable(e.to_string())
    } else {
        SalidaError::Otro(e.to_string())
    }
}

/// Cubo temporal para `serie`, expuesto en la CLI (`--bucket`). Espejo de
/// `proto::Bucket` para NO exponer el tipo del protocolo en la superficie clap.
#[derive(Clone, Copy, clap::ValueEnum)]
enum BucketArg {
    Minute,
    Hour,
    Day,
}
impl From<BucketArg> for Bucket {
    fn from(b: BucketArg) -> Self {
        match b {
            BucketArg::Minute => Bucket::Minute,
            BucketArg::Hour => Bucket::Hour,
            BucketArg::Day => Bucket::Day,
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Verifica conexión con el daemon
    #[command(after_help = "Ejemplo:\n  caudalghost ping -o json")]
    Ping {
        #[command(flatten)]
        salida: OpcionesSalida,
    },
    /// Actividad de los últimos segundos
    #[command(after_help = "Ejemplo:\n  caudalghost now -o json")]
    Now {
        #[arg(long, default_value_t = 60)]
        seconds: u32,
        /// Listar también el loopback (tráfico interno; nunca suma)
        #[arg(long)]
        all: bool,
        #[command(flatten)]
        salida: OpcionesSalida,
    },
    /// Totales por rango
    #[command(after_help = "Ejemplo:\n  caudalghost total hoy -o csv")]
    Total {
        /// Rango histórico. Tokens válidos (ver más abajo).
        #[arg(value_name = "RANGO", long_help = ayuda_rango())]
        rango: String,
        /// Listar también el loopback (tráfico interno; nunca suma)
        #[arg(long)]
        all: bool,
        #[command(flatten)]
        salida: OpcionesSalida,
    },
    /// Top de aplicaciones: por rango histórico o ventana en vivo
    #[command(
        group(
            clap::ArgGroup::new("rango_top")
                .args(["rango_pos", "rango_flag"])
                .multiple(false)
        ),
        after_help = "Ejemplo:\n  caudalghost top 7d -n 10 --sort rx"
    )]
    Top {
        /// Rango histórico. Excluyente con --rango y --seconds. Tokens válidos (ver más abajo).
        #[arg(value_name = "RANGO", conflicts_with = "seconds", long_help = ayuda_rango())]
        rango_pos: Option<String>,
        /// Rango histórico, forma equivalente al posicional. Excluyente con --seconds.
        #[arg(long = "rango", value_name = "RANGO", conflicts_with = "seconds", long_help = ayuda_rango())]
        rango_flag: Option<String>,
        /// Ventana en vivo en segundos (excluyente con el rango histórico) [default: 60]
        #[arg(long)]
        seconds: Option<u32>,
        /// Limita a las primeras N filas (tras ordenar por total desc)
        #[arg(short = 'n', long = "limit", value_name = "N")]
        limit: Option<usize>,
        #[command(flatten)]
        salida: OpcionesSalida,
    },
    /// Top de hosts remotos por rango; opcionalmente filtrado por app
    #[command(after_help = "Ejemplo:\n  caudalghost hosts hoy --app firefox -o ndjson")]
    Hosts {
        /// Rango histórico. Tokens válidos (ver más abajo).
        #[arg(value_name = "RANGO", long_help = ayuda_rango())]
        rango: String,
        /// Filtrar por app (p. ej. firefox)
        #[arg(long)]
        app: Option<String>,
        /// Limita a las primeras N filas (tras ordenar por total desc)
        #[arg(short = 'n', long = "limit", value_name = "N")]
        limit: Option<usize>,
        #[command(flatten)]
        salida: OpcionesSalida,
    },
    /// Serie temporal del caudal total por rango (sparkline + tabla)
    #[command(after_help = "Ejemplo:\n  caudalghost serie 7d --bucket day")]
    Serie {
        /// Rango histórico. Tokens válidos (ver más abajo).
        #[arg(value_name = "RANGO", long_help = ayuda_rango())]
        rango: String,
        /// Granularidad del cubo; por defecto se elige según el rango
        #[arg(long, value_enum)]
        bucket: Option<BucketArg>,
        #[command(flatten)]
        salida: OpcionesSalida,
    },
    /// Dashboard interactivo en vivo (TUI pantalla completa)
    Live {
        /// Ventana de historia del gráfico en segundos
        #[arg(long, default_value_t = 600)]
        window: u32,
        /// Listar también el loopback (tráfico interno; nunca suma)
        #[arg(long)]
        all: bool,
        /// Auto-prueba headless: renderiza un frame y sale (sin TTY)
        #[arg(long, hide = true)]
        self_test: bool,
    },
    /// Genera el script de completado de shell (uso interno de empaquetado)
    #[command(hide = true)]
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Genera la página de manual en roff (uso interno de empaquetado)
    #[command(hide = true)]
    Man,
}

/// Secuencia ANSI para limpiar pantalla y volver al origen (usada por --watch).
const LIMPIAR_PANTALLA: &str = "\x1b[2J\x1b[H";

/// `--watch` solo tiene sentido en `-o table`; en máquina, error claro (exit 1).
fn validar_watch(fmt: Formato, watch: bool) -> Result<(), SalidaError> {
    if watch && fmt != Formato::Table {
        return Err(SalidaError::Otro(
            "--watch solo aplica a -o table (para máquina usa un bucle de shell)".into(),
        ));
    }
    Ok(())
}

/// Intervalo efectivo del refresco: mínimo 1 s (evita busy-loop con 0).
fn intervalo_efectivo(interval: u64) -> u64 {
    interval.max(1)
}

/// Ejecuta el comando en bucle hasta Ctrl-C. Corta en el PRIMER error
/// (predecible: sale con su exit code). El primer render va SIN limpiar la
/// pantalla, para que un error inmediato (uso, rango, daemon caído) se muestre
/// sin borrar lo que el usuario tenía en la terminal; los refrescos siguientes
/// sí limpian antes de repintar.
fn ejecutar_en_bucle(cli: &Cli) -> Result<(), SalidaError> {
    let salida = cli
        .salida()
        .expect("--watch solo en subcomandos con OpcionesSalida");
    validar_watch(cli.formato(), true)?;
    let secs = intervalo_efectivo(salida.interval);
    run(cli)?;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(secs));
        escribir(LIMPIAR_PANTALLA);
        run(cli)?;
    }
}

fn main() {
    let cli = Cli::parse();
    let watch = cli.salida().map(|s| s.watch).unwrap_or(false);
    let resultado = if watch {
        ejecutar_en_bucle(&cli)
    } else {
        run(&cli)
    };
    if let Err(e) = resultado {
        if cli.formato() == Formato::Json {
            eprintln!("{}", e.a_json());
        } else {
            eprintln!("error: {}", e.mensaje_humano());
        }
        std::process::exit(e.exit_code());
    }
}

/// Llama al socket y clasifica un fallo de conexión como `DaemonInalcanzable`
/// (vía `caudalghost_core::client::ConexionError`) en vez de dejarlo como un
/// error genérico.
fn llamar(socket: &std::path::Path, req: &Request) -> Result<Response, SalidaError> {
    client::call(socket, req).map_err(clasifica_error_conexion)
}

/// Resuelve un token de rango o lo reporta como `RangoInvalido`.
fn resolver_rango(rango: &str) -> Result<range::Window, SalidaError> {
    range::resolve(rango, &jiff::ZonedDateTime::now()).map_err(SalidaError::RangoInvalido)
}

/// Resuelve el socket a usar con precedencia `--socket` > `CAUDALGHOST_SOCKET`
/// (env) > default XDG (`resolve_client_socket`).
fn resolver_socket(flag: Option<PathBuf>, env: Option<String>) -> PathBuf {
    flag.or_else(|| env.map(PathBuf::from))
        .unwrap_or_else(caudalghost_core::paths::resolve_client_socket)
}

/// Texto de ayuda extendida para el argumento `<RANGO>`: lista los tokens
/// válidos desde la fuente única `range::tokens_ayuda()` (help + error de
/// `resolve` comparten la misma lista).
fn ayuda_rango() -> String {
    format!("Tokens válidos: {}", range::tokens_ayuda())
}

/// `--version` "rico": versión de Cargo.toml + hash corto de git + fecha de
/// build, inyectados en tiempo de compilación por `build.rs` vía
/// `CG_GIT_HASH`/`CG_BUILD_DATE`. `build.rs` obtiene la fecha con
/// `date -u +%Y-%m-%d` (o la deriva de `SOURCE_DATE_EPOCH` si está presente,
/// para builds reproducibles); si `git`/`date` no están disponibles al
/// compilar, degrada esos campos a `"desconocido"` sin fallar el build; en
/// tiempo de ejecución esta función nunca invoca `git`/`date`, solo lee las
/// env compiladas.
fn long_version() -> &'static str {
    const VERSION: &str = env!("CARGO_PKG_VERSION");
    const HASH: &str = env!("CG_GIT_HASH");
    const FECHA: &str = env!("CG_BUILD_DATE");
    Box::leak(format!("{VERSION} ({HASH} {FECHA})").into_boxed_str())
}

/// Rango efectivo de `top`: posicional o `--rango` (mutuamente excluyentes vía
/// `ArgGroup`, así que a lo sumo uno de los dos está presente).
fn rango_de_top(cli: &Cli) -> Option<String> {
    match &cli.cmd {
        Cmd::Top {
            rango_pos,
            rango_flag,
            ..
        } => rango_pos.clone().or_else(|| rango_flag.clone()),
        _ => None,
    }
}

/// Si la respuesta es `Response::Error`, la convierte en `SalidaError::ErrorNegocio`.
fn rechaza_si_error(resp: &Response) -> Result<(), SalidaError> {
    if let Response::Error { message } = resp {
        Err(SalidaError::ErrorNegocio(message.clone()))
    } else {
        Ok(())
    }
}

/// Valida los nombres de `--fields` contra las columnas válidas del comando.
fn validar_fields(pedidos: &[String], validos: &[&str]) -> Result<(), SalidaError> {
    for f in pedidos {
        if !validos.iter().any(|v| v == f) {
            return Err(SalidaError::Otro(format!(
                "campo desconocido '{f}'; válidos: {}",
                validos.join(", ")
            )));
        }
    }
    Ok(())
}

/// Devuelve las columnas `--fields` a proyectar (o `None`), validando que el
/// formato sea máquina (csv/json/ndjson) y que los nombres existan en `T`.
fn fields_para<T: render::Tabulable>(
    salida: &OpcionesSalida,
) -> Result<Option<Vec<String>>, SalidaError> {
    if salida.fields.is_empty() {
        return Ok(None);
    }
    if salida.formato() == Formato::Table {
        return Err(SalidaError::Otro(
            "--fields aplica a csv/json/ndjson (no a table)".into(),
        ));
    }
    validar_fields(&salida.fields, &T::cabecera())?;
    Ok(Some(salida.fields.clone()))
}

/// Compara dos valores crudos: números por magnitud, strings lexicográficamente.
fn cmp_valor(a: &Option<serde_json::Value>, b: &Option<serde_json::Value>) -> std::cmp::Ordering {
    use serde_json::Value;
    match (a, b) {
        (Some(Value::Number(x)), Some(Value::Number(y))) => {
            x.as_u64().unwrap_or(0).cmp(&y.as_u64().unwrap_or(0))
        }
        (Some(Value::String(x)), Some(Value::String(y))) => x.cmp(y),
        _ => std::cmp::Ordering::Equal,
    }
}

/// Ordena `filas` por `campo` (descendente) si viene; luego, si `reverse`,
/// invierte el resultado (así `--reverse` solo invierte el orden por defecto).
fn ordenar_filas<T: render::Proyectable>(filas: &mut [T], campo: Option<&str>, reverse: bool) {
    if let Some(c) = campo {
        filas.sort_by(|a, b| cmp_valor(&b.valor_crudo(c), &a.valor_crudo(c)));
    }
    if reverse {
        filas.reverse();
    }
}

/// Valida `--sort`/`--reverse` para un comando ordenable de filas `T` y
/// devuelve `(campo, reverse)`. `T::cabecera()` da los campos válidos.
fn orden_para<T: render::Tabulable>(
    salida: &OpcionesSalida,
) -> Result<(Option<String>, bool), SalidaError> {
    if let Some(campo) = &salida.sort {
        if !T::cabecera().iter().any(|c| c == campo) {
            return Err(SalidaError::Otro(format!(
                "campo de orden desconocido '{campo}'; válidos: {}",
                T::cabecera().join(", ")
            )));
        }
    }
    Ok((salida.sort.clone(), salida.reverse))
}

/// `--no-header` solo aplica a -o csv; fuera de csv, error claro.
fn no_header_para(salida: &OpcionesSalida) -> Result<bool, SalidaError> {
    if salida.no_header && salida.formato() != Formato::Csv {
        return Err(SalidaError::Otro("--no-header solo aplica a -o csv".into()));
    }
    Ok(salida.no_header)
}

/// Imprime la salida de `render::emitir` seguida de su salto de línea final
/// — pero solo si `s` no está vacío. `emitir` devuelve `""` en `-o csv`/`-o
/// ndjson` cuando no hay filas (ndjson: `join("\n")` de un iterador vacío);
/// sin este guard, un `print!("{s}"); println!();` a ciegas deja un `\n`
/// suelto (1 byte) en vez de una salida de 0 bytes. Con `s` no vacío el
/// comportamiento es idéntico al `print!`/`println!` de siempre.
fn imprimir(s: &str) {
    if !s.is_empty() {
        escribir(&format!("{s}\n"));
    }
}

/// Escribe en stdout. Si quien leía cerró la tubería (`… | head`), termina con éxito y en
/// silencio: ya tiene lo que quería. (`println!` hace panic en ese caso.)
fn escribir(s: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    if let Err(e) = out.write_all(s.as_bytes()).and_then(|()| out.flush()) {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        eprintln!("error: no pude escribir la salida: {e}");
        std::process::exit(1);
    }
}

/// Cuerpo real de la CLI, ya sin `main()`/`process::exit` de por medio: fácil
/// de probar y de envolver en la clasificación de `SalidaError`.
fn run(cli: &Cli) -> Result<(), SalidaError> {
    let socket = resolver_socket(cli.socket.clone(), std::env::var("CAUDALGHOST_SOCKET").ok());
    match &cli.cmd {
        Cmd::Ping { salida } => {
            if !salida.fields.is_empty() {
                return Err(SalidaError::Otro("--fields no aplica a ping".into()));
            }
            if salida.sort.is_some() || salida.reverse {
                return Err(SalidaError::Otro(
                    "ping no tiene filas que ordenar; --sort/--reverse no aplican".into(),
                ));
            }
            if salida.no_header {
                return Err(SalidaError::Otro("--no-header solo aplica a -o csv".into()));
            }
            let resp = llamar(&socket, &Request::Ping)?;
            if matches!(cli.formato(), Formato::Csv | Formato::Ndjson) {
                return Err(SalidaError::Otro(
                    "este comando no admite -o csv/ndjson (usa table o json); csv/ndjson aplican a total/top/hosts"
                        .into(),
                ));
            }
            rechaza_si_error(&resp)?;
            if let Response::Pong { version, ebpf } = &resp {
                if cli.formato() == Formato::Json {
                    imprimir(&ping_json(version, *ebpf));
                } else {
                    let estado = if *ebpf {
                        "activo"
                    } else {
                        "inactivo (solo interfaces)"
                    };
                    imprimir(&format!(
                        "caudalghostd v{version} responde ✓ · eBPF: {estado}"
                    ));
                }
            }
            Ok(())
        }
        Cmd::Now {
            seconds,
            all,
            salida,
        } => {
            let fields = fields_para::<render::IfaceRow>(salida)?;
            if cli.formato() == Formato::Table && (salida.sort.is_some() || salida.reverse) {
                return Err(SalidaError::Otro(
                    "--sort/--reverse no aplican a now -o table".into(),
                ));
            }
            let (campo, rev) = orden_para::<render::IfaceRow>(salida)?;
            let no_header = no_header_para(salida)?;
            let resp = llamar(&socket, &Request::Snapshot { seconds: *seconds })?;
            rechaza_si_error(&resp)?;
            if let Response::Snapshot { samples, clases } = &resp {
                if cli.formato() == Formato::Table {
                    let secs = caudalghost_core::types::segundos(samples);
                    let filas: Vec<_> = agrega_series(samples)
                        .into_iter()
                        .filter(|(i, _, _, _)| *all || i != "lo")
                        .collect();
                    if !cli.quiet() {
                        let titulo_txt = format!("⏱ últimos {secs} s");
                        if cli.color() {
                            imprimir(&render::titulo(&titulo_txt));
                        } else {
                            imprimir(&titulo_txt);
                        }
                    }
                    imprimir(&render::tabla_now(&filas, secs, cli.units()).to_string());
                } else {
                    let mut filas_maquina = filas_now_maquina(samples, clases, *all);
                    ordenar_filas(&mut filas_maquina, campo.as_deref(), rev);
                    imprimir(&render::emitir(
                        &filas_maquina,
                        cli.formato(),
                        cli.units(),
                        cli.quiet(),
                        cli.color(),
                        "⏱ now",
                        None,
                        fields.as_deref(),
                        no_header,
                    ));
                }
            }
            Ok(())
        }
        Cmd::Total { rango, all, salida } => {
            let fields = fields_para::<render::IfaceRow>(salida)?;
            let (campo, rev) = orden_para::<render::IfaceRow>(salida)?;
            let no_header = no_header_para(salida)?;
            let w = resolver_rango(rango)?;
            let resp = llamar(
                &socket,
                &Request::Total {
                    start: w.start,
                    end: w.end,
                },
            )?;
            rechaza_si_error(&resp)?;
            if let Response::Total { rows, clases } = &resp {
                let filas = rows.iter().map(|r| (r.iface.clone(), r.rx, r.tx)).collect();
                let mut filtradas = render::IfaceRow::desde(filas, clases);
                filtradas.retain(|f| *all || f.clase != Clase::Loopback);
                ordenar_filas(&mut filtradas, campo.as_deref(), rev);
                imprimir(&render::emitir(
                    &filtradas,
                    cli.formato(),
                    cli.units(),
                    cli.quiet(),
                    cli.color(),
                    &format!("Σ rango: {rango}"),
                    None,
                    fields.as_deref(),
                    no_header,
                ));
            }
            Ok(())
        }
        Cmd::Top {
            seconds,
            limit,
            salida,
            ..
        } => {
            let fields = fields_para::<caudalghost_core::proto::AppRow>(salida)?;
            let (campo, rev) = orden_para::<caudalghost_core::proto::AppRow>(salida)?;
            let no_header = no_header_para(salida)?;
            let rango = rango_de_top(cli);
            match (rango, seconds) {
                (Some(rango), None) => {
                    let w = resolver_rango(&rango)?;
                    let resp = llamar(
                        &socket,
                        &Request::TotalApps {
                            start: w.start,
                            end: w.end,
                        },
                    )?;
                    rechaza_si_error(&resp)?;
                    if let Response::TotalApps { rows } = &resp {
                        let mut ordenadas = rows.clone();
                        ordenadas.sort_by_key(|r| std::cmp::Reverse(r.rx + r.tx));
                        ordenar_filas(&mut ordenadas, campo.as_deref(), rev);
                        imprimir(&render::emitir(
                            &ordenadas,
                            cli.formato(),
                            cli.units(),
                            cli.quiet(),
                            cli.color(),
                            &format!("⛰ top apps · rango: {rango}"),
                            *limit,
                            fields.as_deref(),
                            no_header,
                        ));
                    }
                    Ok(())
                }
                (None, secs) => {
                    let seconds = secs.unwrap_or(60);
                    let resp = llamar(&socket, &Request::Snapshot { seconds })?;
                    rechaza_si_error(&resp)?;
                    if let Response::Snapshot { samples, .. } = &resp {
                        let filas = agrega_apps(samples);
                        let mut rows: Vec<caudalghost_core::proto::AppRow> = filas
                            .into_iter()
                            .map(|(app, rx, tx)| caudalghost_core::proto::AppRow { app, rx, tx })
                            .collect();
                        ordenar_filas(&mut rows, campo.as_deref(), rev);
                        let etiqueta = format!("últimos {seconds} s");
                        imprimir(&render::emitir(
                            &rows,
                            cli.formato(),
                            cli.units(),
                            cli.quiet(),
                            cli.color(),
                            &format!("⛰ top apps · {etiqueta}"),
                            *limit,
                            fields.as_deref(),
                            no_header,
                        ));
                    }
                    Ok(())
                }
                (Some(_), Some(_)) => unreachable!("clap conflicts_with lo impide"),
            }
        }
        Cmd::Hosts {
            rango,
            app,
            limit,
            salida,
        } => {
            let fields = fields_para::<caudalghost_core::proto::RemoteRow>(salida)?;
            let (campo, rev) = orden_para::<caudalghost_core::proto::RemoteRow>(salida)?;
            let no_header = no_header_para(salida)?;
            let w = resolver_rango(rango)?;
            let resp = llamar(
                &socket,
                &Request::TopRemotes {
                    start: w.start,
                    end: w.end,
                    app: app.clone(),
                },
            )?;
            rechaza_si_error(&resp)?;
            if let Response::TopRemotes { rows } = &resp {
                if rows.is_empty() && cli.formato() == Formato::Table {
                    if let Some(a) = app {
                        eprintln!("{}", aviso_sin_datos_app(a, rango));
                        return Ok(());
                    }
                }
                let mut ordenados = rows.clone();
                ordenados.sort_by_key(|r| std::cmp::Reverse(r.rx + r.tx));
                ordenar_filas(&mut ordenados, campo.as_deref(), rev);
                let mut etiqueta = match app {
                    Some(a) => format!("🌐 hosts · {a} · rango: {rango}"),
                    None => format!("🌐 hosts · rango: {rango}"),
                };
                // Más atrás solo queda el total de cada día UTC: se dice, no se disimula.
                let detalle = caudalghost_core::retention::REMOTE_HOUR_RETENTION_SECS;
                if w.start < jiff::Timestamp::now().as_second() - detalle {
                    etiqueta += " · aproximado: hace más de 90 días solo queda el día UTC";
                }
                imprimir(&render::emitir(
                    &ordenados,
                    cli.formato(),
                    cli.units(),
                    cli.quiet(),
                    cli.color(),
                    &etiqueta,
                    *limit,
                    fields.as_deref(),
                    no_header,
                ));
            }
            Ok(())
        }
        Cmd::Serie {
            rango,
            bucket,
            salida,
        } => {
            if salida.sort.is_some() || salida.reverse {
                return Err(SalidaError::Otro(
                    "serie es cronológica; no admite --sort/--reverse".into(),
                ));
            }
            let fields = fields_para::<render::SerieRow>(salida)?;
            let no_header = no_header_para(salida)?;
            let ahora = jiff::ZonedDateTime::now();
            let w = range::resolve(rango, &ahora).map_err(SalidaError::RangoInvalido)?;
            let bucket = bucket.map(Bucket::from).unwrap_or_else(|| {
                range::pick_bucket(w.start, w.end, ahora.timestamp().as_second())
            });
            let resp = caudalghost_core::client::serie(&socket, w.start, w.end, bucket, &ahora)
                .map_err(clasifica_error_conexion)?;
            rechaza_si_error(&resp)?;
            if let Response::Series { points } = &resp {
                let rows: Vec<render::SerieRow> = points
                    .iter()
                    .map(|p| render::SerieRow::desde(p, bucket))
                    .collect();
                let label = match bucket {
                    Bucket::Minute => "minuto",
                    Bucket::Hour => "hora",
                    Bucket::Day => "día",
                };
                let titulo_txt = format!("📈 serie · rango: {rango} · cubo: {label}");
                if cli.formato() == Formato::Table {
                    if rows.is_empty() {
                        if !cli.quiet() {
                            imprimir(&aviso_sin_datos_rango(rango));
                        }
                        return Ok(());
                    }
                    if !cli.quiet() {
                        if cli.color() {
                            imprimir(&render::titulo(&titulo_txt));
                        } else {
                            imprimir(&titulo_txt);
                        }
                        let totales: Vec<u64> = rows.iter().map(|r| r.rx + r.tx).collect();
                        imprimir(&render::sparkline(&totales));
                    }
                    // quiet=true: el título/sparkline ya se imprimieron arriba; emitir solo pinta el cuerpo + Σ.
                    imprimir(&render::emitir(
                        &rows,
                        Formato::Table,
                        cli.units(),
                        true,
                        cli.color(),
                        "",
                        None,
                        None,
                        false,
                    ));
                } else {
                    imprimir(&render::emitir(
                        &rows,
                        cli.formato(),
                        cli.units(),
                        cli.quiet(),
                        cli.color(),
                        &titulo_txt,
                        None,
                        fields.as_deref(),
                        no_header,
                    ));
                }
            }
            Ok(())
        }
        Cmd::Live {
            window,
            all,
            self_test,
        } => {
            let r = if *self_test {
                live::self_test()
            } else {
                live::run(&socket, *window, *all)
            };
            r.map_err(|e| SalidaError::Otro(e.to_string()))
        }
        Cmd::Completions { shell } => {
            escribir(&generar_completions(*shell));
            Ok(())
        }
        Cmd::Man => {
            escribir(&generar_man());
            Ok(())
        }
    }
}

/// Genera el script de completado para `shell` a partir de la definición de
/// `Cli` (fuente única: no hay que mantener el listado de subcomandos/flags
/// a mano). Usado por el subcommand oculto `completions` y por `build-debs.sh`.
fn generar_completions(shell: clap_complete::Shell) -> String {
    let mut cmd = Cli::command();
    let nombre = cmd.get_name().to_string();
    let mut buf = Vec::new();
    clap_complete::generate(shell, &mut cmd, nombre, &mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Genera la página de manual (roff) a partir de la misma definición de `Cli`.
/// Usado por el subcommand oculto `man` y por `build-debs.sh`.
fn generar_man() -> String {
    let cmd = Cli::command();
    let man = clap_mangen::Man::new(cmd);
    let mut buf = Vec::new();
    man.render(&mut buf)
        .expect("render de man no debe fallar sobre un buffer en memoria");
    String::from_utf8_lossy(&buf).into_owned()
}

/// Filas "máquina" de `now`: totales agregados por interfaz (sin la serie del
/// sparkline, que solo tiene sentido en la tabla humana), listas para pasar
/// por `render::emitir` en `-o json/csv/ndjson`. `all` conserva `lo` si `true`.
fn filas_now_maquina(
    samples: &[caudalghost_core::types::Sample],
    clases: &Clases,
    all: bool,
) -> Vec<render::IfaceRow> {
    let filas = agrega_series(samples)
        .into_iter()
        .map(|(iface, rx, tx, _serie)| (iface, rx, tx))
        .collect();
    let mut filas = render::IfaceRow::desde(filas, clases);
    filas.retain(|f| all || f.clase != Clase::Loopback);
    filas
}

/// Envoltorio JSON consistente para `ping -o json`: mismo contrato `"schema":1`
/// que el resto de la CLI, en vez del `Response` crudo del daemon.
fn ping_json(version: &str, ebpf: bool) -> String {
    serde_json::json!({"schema": 1, "version": version, "ebpf": ebpf}).to_string()
}

/// Mensaje de aviso cuando `hosts <rango> --app X` no devuelve filas: evita
/// que el usuario vea una tabla vacía sin contexto de qué se filtró.
fn aviso_sin_datos_app(app: &str, rango: &str) -> String {
    format!("sin datos para la app '{app}' en el rango {rango}")
}

/// Aviso cuando `serie <rango>` no devuelve puntos (evita una tabla vacía sin contexto).
fn aviso_sin_datos_rango(rango: &str) -> String {
    format!("sin datos en el rango {rango}")
}

/// Colapsa los AppDelta de una ventana de samples, ordenados por total desc.
fn agrega_apps(samples: &[caudalghost_core::types::Sample]) -> Vec<(String, u64, u64)> {
    use std::collections::HashMap;
    let mut acc: HashMap<String, (u64, u64)> = HashMap::new();
    for s in samples {
        for a in &s.apps {
            let e = acc.entry(a.app.clone()).or_default();
            e.0 += a.rx;
            e.1 += a.tx;
        }
    }
    let mut v: Vec<(String, u64, u64)> = acc.into_iter().map(|(k, (rx, tx))| (k, rx, tx)).collect();
    v.sort_by_key(|(_, rx, tx)| std::cmp::Reverse(rx + tx));
    v
}

/// Agrega samples a (iface, rx_total, tx_total, serie rx+tx por segundo).
/// Las series quedan alineadas: toda iface tiene un valor por sample (0 si no apareció).
fn agrega_series(samples: &[caudalghost_core::types::Sample]) -> Vec<(String, u64, u64, Vec<u64>)> {
    use std::collections::BTreeMap;
    let mut tot: BTreeMap<String, (u64, u64, Vec<u64>)> = BTreeMap::new();
    for (i, s) in samples.iter().enumerate() {
        for d in &s.deltas {
            let e = tot.entry(d.iface.clone()).or_default();
            e.0 += d.rx;
            e.1 += d.tx;
        }
        for (iface, e) in tot.iter_mut() {
            // alinear: rellena con ceros los samples en que la iface no existía
            e.2.resize(i, 0);
            let v = s
                .deltas
                .iter()
                .find(|d| &d.iface == iface)
                .map(|d| d.rx + d.tx)
                .unwrap_or(0);
            e.2.push(v);
        }
    }
    tot.into_iter()
        .map(|(i, (rx, tx, serie))| (i, rx, tx, serie))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use caudalghost_core::types::{IfaceDelta, Sample};

    fn d(iface: &str, rx: u64, tx: u64) -> IfaceDelta {
        IfaceDelta {
            iface: iface.into(),
            rx,
            tx,
        }
    }

    #[test]
    fn agrega_apps_de_snapshot() {
        use caudalghost_core::types::{AppDelta, Sample};
        let samples = vec![
            Sample {
                ts: 0,
                deltas: vec![],
                apps: vec![AppDelta {
                    app: "firefox".into(),
                    rx: 10,
                    tx: 1,
                }],
                flows: vec![],
            },
            Sample {
                ts: 1,
                deltas: vec![],
                apps: vec![],
                flows: vec![],
            }, // tick sin drenado
            Sample {
                ts: 2,
                deltas: vec![],
                apps: vec![
                    AppDelta {
                        app: "firefox".into(),
                        rx: 20,
                        tx: 2,
                    },
                    AppDelta {
                        app: "curl".into(),
                        rx: 5,
                        tx: 5,
                    },
                ],
                flows: vec![],
            },
        ];
        let filas = agrega_apps(&samples);
        assert_eq!(filas.len(), 2);
        // ordenadas por total desc
        assert_eq!(filas[0].0, "firefox");
        assert_eq!((filas[0].1, filas[0].2), (30, 3));
        assert_eq!((filas[1].1, filas[1].2), (5, 5));
    }

    #[test]
    fn exit_code_por_tipo_de_error() {
        use super::SalidaError;
        assert_eq!(SalidaError::Uso.exit_code(), 2);
        assert_eq!(SalidaError::daemon_inalcanzable_de_prueba().exit_code(), 3);
        assert_eq!(SalidaError::ErrorNegocio("x".into()).exit_code(), 4);
        assert_eq!(SalidaError::RangoInvalido("mal".into()).exit_code(), 5);
        assert_eq!(SalidaError::Otro("x".into()).exit_code(), 1);
    }

    #[test]
    fn long_version_incluye_version() {
        let v = super::long_version();
        assert!(v.starts_with(env!("CARGO_PKG_VERSION")));
        // no entra en pánico y trae los tres campos (hash/fecha pueden ser "desconocido")
        assert!(v.contains('(') && v.contains(')'));
    }

    #[test]
    fn error_a_json_estructurado() {
        use super::SalidaError;
        let j = SalidaError::RangoInvalido("rango-malo".into()).a_json();
        assert!(j.contains("\"error\"") && j.contains("rango-malo"));
    }

    /// `Response::Error` del daemon se clasifica como `ErrorNegocio` (exit 4),
    /// listo para re-emitirse como JSON de error si `-o json` — nunca un
    /// `bail!`/panic de Rust sin estructurar.
    #[test]
    fn response_error_se_clasifica_como_error_negocio() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("fake.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut s = stream;
            s.write_all(b"{\"type\":\"error\",\"message\":\"algo salio mal\"}\n")
                .unwrap();
        });

        let cli = Cli::try_parse_from(["caudalghost", "--socket", sock.to_str().unwrap(), "ping"])
            .unwrap();
        let err = run(&cli).expect_err("Response::Error debe devolver Err");
        assert_eq!(err, SalidaError::ErrorNegocio("algo salio mal".to_string()));
        assert_eq!(err.exit_code(), 4);
        let j = err.a_json();
        assert!(j.contains("\"error_negocio\"") && j.contains("algo salio mal"));
    }

    /// Socket inexistente (NotFound) → `DaemonInalcanzable` (exit 3), usando
    /// la clasificación de `caudalghost_core::client::ConexionError`.
    #[test]
    fn socket_inexistente_se_clasifica_como_daemon_inalcanzable() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("no-existe.sock");
        let cli = Cli::try_parse_from(["caudalghost", "--socket", sock.to_str().unwrap(), "ping"])
            .unwrap();
        let err = run(&cli).expect_err("socket inexistente debe devolver Err");
        assert_eq!(err.exit_code(), 3);
        assert!(matches!(err, SalidaError::DaemonInalcanzable(_)));
    }

    /// `ping` con `-o csv`/`-o ndjson` se rechaza con un mensaje claro (no es
    /// tabular, no pasa por `render::emitir`).
    #[test]
    fn ping_rechaza_csv_y_ndjson() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        fn responde_pong(sock: &std::path::Path) {
            let listener = UnixListener::bind(sock).unwrap();
            std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut s = stream;
                s.write_all(b"{\"type\":\"pong\",\"version\":\"0.0.0\",\"ebpf\":false}\n")
                    .unwrap();
            });
        }

        for formato in ["csv", "ndjson"] {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("fake.sock");
            responde_pong(&sock);
            let cli = Cli::try_parse_from([
                "caudalghost",
                "--socket",
                sock.to_str().unwrap(),
                "ping",
                "-o",
                formato,
            ])
            .unwrap();
            let err = run(&cli).expect_err(&format!("ping -o {formato} debe devolver Err"));
            assert!(
                matches!(err, SalidaError::Otro(_)),
                "formato {formato}: {err:?}"
            );
            assert_eq!(err.exit_code(), 1);
            assert!(err.mensaje_humano().contains("csv/ndjson"));
        }
    }

    /// `now` con `-o csv`/`-o ndjson` ya no se rechaza: pasa por `render::emitir`
    /// (vía `filas_now_maquina`) igual que `total/top/hosts`.
    #[test]
    fn now_acepta_csv_y_ndjson() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        fn responde_snapshot(sock: &std::path::Path) {
            let listener = UnixListener::bind(sock).unwrap();
            std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut s = stream;
                s.write_all(
                    b"{\"type\":\"snapshot\",\"samples\":[{\"ts\":0,\"deltas\":[{\"iface\":\"eth0\",\"rx\":100,\"tx\":10}],\"apps\":[],\"flows\":[]}]}\n",
                )
                .unwrap();
            });
        }

        for formato in ["csv", "ndjson"] {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("fake.sock");
            responde_snapshot(&sock);
            let cli = Cli::try_parse_from([
                "caudalghost",
                "--socket",
                sock.to_str().unwrap(),
                "now",
                "-o",
                formato,
            ])
            .unwrap();
            run(&cli).unwrap_or_else(|e| panic!("now -o {formato} no debe fallar: {e:?}"));
        }
    }

    /// Rango inválido en `total` → `RangoInvalido` (exit 5), sin llegar a tocar el socket.
    #[test]
    fn rango_invalido_en_total_es_exit_5() {
        let cli = Cli::try_parse_from(["caudalghost", "total", "no-es-un-rango"]).unwrap();
        let err = run(&cli).expect_err("rango inválido debe devolver Err");
        assert_eq!(err.exit_code(), 5);
        assert!(matches!(err, SalidaError::RangoInvalido(_)));
    }

    #[test]
    fn series_alineadas_con_iface_tardia() {
        let samples = vec![
            Sample {
                ts: 0,
                deltas: vec![d("eth0", 10, 5)],
                apps: vec![],
                flows: vec![],
            },
            Sample {
                ts: 1,
                deltas: vec![d("eth0", 20, 5), d("wlan0", 100, 50)],
                apps: vec![],
                flows: vec![],
            },
            Sample {
                ts: 2,
                deltas: vec![d("eth0", 30, 5), d("wlan0", 200, 50)],
                apps: vec![],
                flows: vec![],
            },
        ];
        let filas = agrega_series(&samples);
        assert_eq!(filas.len(), 2);
        let eth = &filas[0];
        let wlan = &filas[1];
        assert_eq!(eth.3, vec![15, 25, 35]);
        assert_eq!(
            wlan.3,
            vec![0, 150, 250],
            "iface tardía debe llevar 0 inicial"
        );
        assert_eq!((wlan.1, wlan.2), (300, 100));
    }

    #[test]
    fn top_acepta_posicional_y_flag_equivalentes() {
        let a = Cli::try_parse_from(["caudalghost", "top", "hoy"]).unwrap();
        let b = Cli::try_parse_from(["caudalghost", "top", "--rango", "hoy"]).unwrap();
        assert_eq!(rango_de_top(&a), Some("hoy".to_string()));
        assert_eq!(rango_de_top(&b), Some("hoy".to_string()));
        // posicional + --rango a la vez => error (ArgGroup)
        assert!(Cli::try_parse_from(["caudalghost", "top", "hoy", "--rango", "ayer"]).is_err());
    }

    #[test]
    fn top_y_hosts_aceptan_limit_pero_no_all() {
        assert!(Cli::try_parse_from(["caudalghost", "top", "hoy", "-n", "5"]).is_ok());
        assert!(Cli::try_parse_from(["caudalghost", "hosts", "hoy", "--limit", "5"]).is_ok());
        // `--all` no aplica: AppRow/RemoteRow no tienen interfaz que filtrar.
        assert!(Cli::try_parse_from(["caudalghost", "top", "hoy", "--all"]).is_err());
        assert!(Cli::try_parse_from(["caudalghost", "hosts", "hoy", "--all"]).is_err());
    }

    #[test]
    fn genera_completions_bash() {
        let s = super::generar_completions(clap_complete::Shell::Bash);
        assert!(s.contains("caudalghost"));
    }

    #[test]
    fn now_maquina_por_emitir_con_schema() {
        let samples = vec![Sample {
            ts: 0,
            deltas: vec![IfaceDelta {
                iface: "eth0".into(),
                rx: 100,
                tx: 10,
            }],
            apps: vec![],
            flows: vec![],
        }];
        let filas = super::filas_now_maquina(&samples, &Default::default(), /*all=*/ false);
        assert_eq!(filas.len(), 1);
        assert_eq!(filas[0].iface, "eth0");
        // json de emitir sobre esas filas lleva "schema":1
        let j = crate::render::emitir(
            &filas,
            crate::render::Formato::Json,
            crate::render::UnitMode::Binary,
            true,
            false,
            "now",
            None,
            None,
            false,
        );
        assert!(j.contains("\"schema\""));
    }

    #[test]
    fn ping_json_lleva_schema() {
        let j = super::ping_json("1.2.3", true);
        assert!(j.contains("\"schema\"") && j.contains("1.2.3") && j.contains("ebpf"));
    }

    #[test]
    fn socket_precedencia_flag_env_default() {
        use std::path::PathBuf;
        assert_eq!(
            resolver_socket(Some(PathBuf::from("/f")), Some("/e".into())),
            PathBuf::from("/f")
        );
        assert_eq!(
            resolver_socket(None, Some("/e".into())),
            PathBuf::from("/e")
        );
        // None/None => default XDG (no vacío)
        assert!(!resolver_socket(None, None).as_os_str().is_empty());
    }

    #[test]
    fn hosts_app_vacio_da_aviso_en_texto() {
        let m = super::aviso_sin_datos_app("noexiste", "hoy");
        assert!(m.contains("noexiste") && m.contains("hoy"));
    }

    #[test]
    fn live_help_no_lista_flags_de_salida() {
        use clap::CommandFactory;
        let mut cmd = super::Cli::command();
        let mut live = cmd.find_subcommand_mut("live").unwrap().clone();
        let help = live.render_help().to_string();
        assert!(
            !help.contains("--output"),
            "live no debe listar --output: {help}"
        );
        assert!(!help.contains("--units"));
    }

    #[test]
    fn total_help_si_lista_flags_de_salida() {
        use clap::CommandFactory;
        let mut cmd = super::Cli::command();
        let mut total = cmd.find_subcommand_mut("total").unwrap().clone();
        let help = total.render_help().to_string();
        assert!(help.contains("--output") && help.contains("--units"));
    }

    #[test]
    fn subcomandos_muestran_ejemplo_en_help() {
        use clap::CommandFactory;
        for (nombre, aguja) in [
            ("top", "caudalghost top"),
            ("serie", "caudalghost serie"),
            ("hosts", "caudalghost hosts"),
        ] {
            let mut cmd = super::Cli::command();
            let mut sub = cmd.find_subcommand_mut(nombre).unwrap().clone();
            let help = sub.render_long_help().to_string();
            assert!(
                help.contains("Ejemplo") && help.contains(aguja),
                "{nombre}: {help}"
            );
        }
    }

    #[test]
    fn serie_ndjson_una_linea_por_punto() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("fake.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut s = stream;
            s.write_all(b"{\"type\":\"series\",\"points\":[{\"ts\":0,\"rx\":10,\"tx\":1},{\"ts\":3600,\"rx\":20,\"tx\":2}]}\n").unwrap();
        });
        let cli = Cli::try_parse_from([
            "caudalghost",
            "--socket",
            sock.to_str().unwrap(),
            "serie",
            "hoy",
            "-o",
            "ndjson",
        ])
        .unwrap();
        run(&cli).expect("serie ndjson no debe fallar");
    }

    #[test]
    fn serie_rango_invalido_exit_5() {
        let cli = Cli::try_parse_from(["caudalghost", "serie", "no-es-rango"]).unwrap();
        let err = run(&cli).expect_err("rango inválido");
        assert_eq!(err.exit_code(), 5);
    }

    #[test]
    fn serie_acepta_bucket_explicito_y_hereda_salida() {
        let ok =
            Cli::try_parse_from(["caudalghost", "serie", "7d", "--bucket", "day", "-o", "csv"]);
        assert!(ok.is_ok());
        let malo = Cli::try_parse_from(["caudalghost", "serie", "7d", "--bucket", "siglo"]);
        assert!(malo.is_err());
    }

    #[test]
    fn aviso_sin_datos_rango_menciona_el_rango() {
        assert!(super::aviso_sin_datos_rango("7d").contains("7d"));
    }

    #[test]
    fn top_csv_fields_proyecta() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("f.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut l = String::new();
            reader.read_line(&mut l).unwrap();
            let mut s = stream;
            s.write_all(b"{\"type\":\"total_apps\",\"rows\":[{\"app\":\"firefox\",\"rx\":100,\"tx\":20}]}\n")
                .unwrap();
        });
        let cli = Cli::try_parse_from([
            "caudalghost",
            "--socket",
            sock.to_str().unwrap(),
            "top",
            "hoy",
            "-o",
            "csv",
            "--fields",
            "app,total",
        ])
        .unwrap();
        run(&cli).expect("top csv fields");
    }

    #[test]
    fn fields_invalido_es_error() {
        let cli =
            Cli::try_parse_from(["caudalghost", "top", "hoy", "-o", "csv", "--fields", "nope"])
                .unwrap();
        let salida = cli.salida().unwrap();
        let r = fields_para::<caudalghost_core::proto::AppRow>(salida);
        assert!(r.is_err());
    }

    #[test]
    fn fields_en_table_es_error() {
        let cli = Cli::try_parse_from(["caudalghost", "top", "hoy", "--fields", "app"]).unwrap();
        let salida = cli.salida().unwrap();
        assert!(fields_para::<caudalghost_core::proto::AppRow>(salida).is_err());
    }

    #[test]
    fn validar_watch_solo_table() {
        assert!(super::validar_watch(Formato::Table, true).is_ok());
        let e = super::validar_watch(Formato::Json, true).unwrap_err();
        assert_eq!(e.exit_code(), 1);
        assert!(super::validar_watch(Formato::Csv, true).is_err());
        assert!(super::validar_watch(Formato::Json, false).is_ok()); // sin watch, no valida
    }

    #[test]
    fn intervalo_efectivo_minimo_uno() {
        assert_eq!(super::intervalo_efectivo(0), 1);
        assert_eq!(super::intervalo_efectivo(5), 5);
    }

    #[test]
    fn watch_parsea_en_datos_no_en_live() {
        assert!(
            Cli::try_parse_from(["caudalghost", "total", "hoy", "--watch", "--interval", "5"])
                .is_ok()
        );
        assert!(Cli::try_parse_from(["caudalghost", "serie", "hoy", "--watch"]).is_ok());
        assert!(Cli::try_parse_from(["caudalghost", "live", "--watch"]).is_err());
        // live no lleva OpcionesSalida
    }

    #[test]
    fn cmp_valor_numeros_y_strings() {
        use serde_json::json;
        use std::cmp::Ordering;
        assert_eq!(
            super::cmp_valor(&Some(json!(10)), &Some(json!(2))),
            Ordering::Greater
        );
        assert_eq!(
            super::cmp_valor(&Some(json!("a")), &Some(json!("b"))),
            Ordering::Less
        );
    }

    #[test]
    fn ordenar_filas_desc_y_reverse() {
        use caudalghost_core::proto::AppRow;
        let mut v = vec![
            AppRow {
                app: "a".into(),
                rx: 1,
                tx: 0,
            }, // total 1
            AppRow {
                app: "b".into(),
                rx: 30,
                tx: 0,
            }, // total 30
            AppRow {
                app: "c".into(),
                rx: 10,
                tx: 0,
            }, // total 10
        ];
        super::ordenar_filas(&mut v, Some("total"), false); // desc
        assert_eq!(
            v.iter().map(|r| r.app.clone()).collect::<Vec<_>>(),
            ["b", "c", "a"]
        );
        super::ordenar_filas(&mut v, Some("total"), true); // asc (reverse)
        assert_eq!(
            v.iter().map(|r| r.app.clone()).collect::<Vec<_>>(),
            ["a", "c", "b"]
        );
        // por nombre desc
        super::ordenar_filas(&mut v, Some("app"), false);
        assert_eq!(
            v.iter().map(|r| r.app.clone()).collect::<Vec<_>>(),
            ["c", "b", "a"]
        );
    }

    #[test]
    fn orden_para_valida_campo_y_rechaza_serie() {
        // top acepta app/rx/tx/total; campo inválido -> error
        let ok = Cli::try_parse_from(["caudalghost", "top", "hoy", "--sort", "total"]);
        assert!(ok.is_ok());
        let malo = Cli::try_parse_from(["caudalghost", "top", "hoy", "--sort", "noexiste"]);
        assert!(malo.is_ok()); // clap parsea; el error es de negocio, se prueba en run() abajo
                               // serie con --sort -> parsea pero run() debe rechazar (probado en Step de integración)
        assert!(Cli::try_parse_from(["caudalghost", "serie", "hoy", "--sort", "total"]).is_ok());
        assert!(Cli::try_parse_from(["caudalghost", "top", "hoy", "--reverse"]).is_ok());
    }

    #[test]
    fn top_ordena_por_rx_asc_con_reverse_en_csv() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("f.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut l = String::new();
            reader.read_line(&mut l).unwrap();
            let mut s = stream;
            s.write_all(b"{\"type\":\"total_apps\",\"rows\":[{\"app\":\"a\",\"rx\":50,\"tx\":0},{\"app\":\"b\",\"rx\":10,\"tx\":0},{\"app\":\"c\",\"rx\":30,\"tx\":0}]}\n")
                .unwrap();
        });
        let cli = Cli::try_parse_from([
            "caudalghost",
            "--socket",
            sock.to_str().unwrap(),
            "top",
            "hoy",
            "-o",
            "csv",
            "--sort",
            "rx",
            "--reverse",
        ])
        .unwrap();
        // Solo verificamos que corre sin error; el orden se prueba vía ordenar_filas
        // directamente arriba (esta prueba cubre el wiring end-to-end).
        run(&cli).expect("top csv --sort rx --reverse no debe fallar");
    }

    #[test]
    fn serie_rechaza_sort_y_reverse() {
        let cli = Cli::try_parse_from(["caudalghost", "serie", "hoy", "--sort", "total"]).unwrap();
        let err = run(&cli).expect_err("serie con --sort debe rechazar");
        assert!(err.mensaje_humano().contains("cronológica"));

        let cli2 = Cli::try_parse_from(["caudalghost", "serie", "hoy", "--reverse"]).unwrap();
        let err2 = run(&cli2).expect_err("serie con --reverse debe rechazar");
        assert!(err2.mensaje_humano().contains("cronológica"));
    }

    #[test]
    fn ping_rechaza_sort_y_reverse() {
        let cli = Cli::try_parse_from(["caudalghost", "ping", "--sort", "total"]).unwrap();
        let err = run(&cli).expect_err("ping con --sort debe rechazar");
        assert!(err.mensaje_humano().contains("sort") || err.mensaje_humano().contains("orden"));
    }

    #[test]
    fn now_table_rechaza_sort_y_reverse() {
        let cli = Cli::try_parse_from(["caudalghost", "now", "--sort", "rx"]).unwrap();
        let err = run(&cli).expect_err("now -o table con --sort debe rechazar");
        assert!(err.mensaje_humano().contains("now -o table"));
    }

    #[test]
    fn orden_para_rechaza_campo_desconocido_en_run() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("f.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut l = String::new();
            reader.read_line(&mut l).unwrap();
            let mut s = stream;
            s.write_all(
                b"{\"type\":\"total_apps\",\"rows\":[{\"app\":\"a\",\"rx\":50,\"tx\":0}]}\n",
            )
            .unwrap();
        });
        let cli = Cli::try_parse_from([
            "caudalghost",
            "--socket",
            sock.to_str().unwrap(),
            "top",
            "hoy",
            "--sort",
            "noexiste",
        ])
        .unwrap();
        let err = run(&cli).expect_err("campo de orden desconocido debe rechazar");
        assert!(err.mensaje_humano().contains("noexiste"));
    }
}
