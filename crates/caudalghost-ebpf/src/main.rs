#![no_std]
#![no_main]
#![feature(asm_experimental_arch)]

//! Sensor: cuenta los bytes TCP y UDP que cada proceso envía y recibe, una sola vez.
//!
//! Se cuenta en `sock_send_length` y `sock_recv_length`, los dos puntos que el kernel ofrece
//! para esto: cada envío y cada lectura de un socket pasa por ellos UNA vez, al terminar,
//! cuando ya se sabe cuántos bytes se aceptaron o entregaron. Así un envío a medias que se
//! reintenta, o una lectura con `MSG_PEEK`, no inflan la cifra.
//!
//! Cada punto lleva DOS copias del contador. El kernel se salta un programa si otro hilo fue
//! interrumpido dentro de él en ese mismo procesador, y esa cuenta se perdería. La primera
//! copia cuenta y deja un acuse en la ficha del hilo; la segunda, que corre justo después,
//! solo cuenta si no lo encuentra. Para perder un dato, el kernel tendría que saltarse dos
//! seguidas.
//!
//! De un datagrama UDP falta ahí el otro extremo. Lo anota otro programa un momento antes,
//! dentro de la misma llamada. Si el kernel se lo salta, el dato sale «(sin nombre)», pero
//! los bytes están.
//!
//! La excepción es `tcp_splice_read` (leer de un socket hacia una tubería, como algunos
//! proxies): no pasa por `sock_recv_length` y se cuenta al volver de ella.
//!
//! Quedan fuera caminos poco comunes que se saltan el socket: `TCP_ZEROCOPY_RECEIVE`,
//! io_uring zcrx y `splice` desde kTLS.

use aya_ebpf::{
    bindings::BPF_NOEXIST,
    helpers::{bpf_get_current_comm, bpf_get_current_pid_tgid, bpf_probe_read_kernel},
    macros::{btf_tracepoint, fentry, fexit, map},
    maps::{Array, HashMap, LruHashMap},
    programs::{BtfTracePointContext, FEntryContext, FExitContext},
};
use caudalghost_ebpf_common::{FlowKey, TrafficVal, MAX_FLUJOS, MAX_NOMBRES};
use core::ffi::c_void;
use core::ptr::{addr_of, read_volatile};

// Dos mapas que se turnan: se escribe en el activo mientras el daemon lee y vacía el otro,
// que ya nadie toca. Así no se pierde ni se repite un byte entre leer y borrar.
#[map]
static TRAFICO_A: HashMap<FlowKey, TrafficVal> = HashMap::with_max_entries(MAX_FLUJOS, 0);
#[map]
static TRAFICO_B: HashMap<FlowKey, TrafficVal> = HashMap::with_max_entries(MAX_FLUJOS, 0);
/// Mapa activo: 0 = A, 1 = B. Lo cambia el daemon.
#[map]
static ACTIVO: Array<u32> = Array::with_max_entries(1, 0);
/// Bytes que no cupieron en el mapa. El daemon los suma como «(desconocido)»: se pierde de
/// quién eran, no cuántos.
#[map]
static SIN_SITIO: Array<TrafficVal> = Array::with_max_entries(1, 0);
/// Nombre de cada proceso, por si muere antes de que el daemon lo busque en /proc.
#[map]
static NOMBRES: LruHashMap<u32, [u8; 16]> = LruHashMap::with_max_entries(MAX_NOMBRES, 0);
/// Ficha de cada hilo: lo que un programa le deja dicho al siguiente dentro de una misma
/// llamada.
#[map]
static HILOS: LruHashMap<u32, Hilo> = LruHashMap::with_max_entries(16_384, 0);

#[repr(C)]
#[derive(Clone, Copy)]
struct Hilo {
    /// Socket del datagrama UDP que tiene a medias (0: ninguno), cuánto ocupa y con quién es.
    sk: u64,
    bytes: u32,
    remoto: Remoto,
    /// 1 si la primera copia del contador ya contó esta llamada.
    acuse: u32,
    // El kernel exige que todos los bytes tengan valor: sin huecos.
    _pad: u32,
}

// Posición de cada campo en las estructuras de ESTE kernel. Las pone el daemon al cargar,
// leídas de su BTF.
#[no_mangle]
static SOCKET_SK: u32 = 0;
#[no_mangle]
static SK_PROTOCOLO: u32 = 0;
#[no_mangle]
static SK_FAMILIA: u32 = 0;
#[no_mangle]
static SK_DADDR: u32 = 0;
#[no_mangle]
static SK_V6_DADDR: u32 = 0;
#[no_mangle]
static MSG_NOMBRE: u32 = 0;
#[no_mangle]
static SKB_LARGO: u32 = 0;
#[no_mangle]
static SKB_CABEZA: u32 = 0;
#[no_mangle]
static SKB_RED: u32 = 0;

const AF_INET: u16 = 2;
const AF_INET6: u16 = 10;
const TCP: u16 = 6;
const UDP: u16 = 17;
const UDPLITE: u16 = 136;
const MPTCP: u16 = 262;
const MSG_PEEK: i32 = 0x02;
const MSG_ERRQUEUE: i32 = 0x2000;

/// El otro extremo de un flujo: la dirección (IPv4 en los 4 primeros bytes) y 4, 6 o 0 (sin
/// dato).
#[repr(C)]
#[derive(Clone, Copy)]
struct Remoto {
    addr: [u8; 16],
    family: u32,
}
const SIN_DATO: Remoto = Remoto {
    addr: [0; 16],
    family: 0,
};

/// Lee un campo del kernel. `desp` es una de las posiciones de arriba (volátil: el
/// compilador no sabe que el daemon las cambia).
#[inline(always)]
fn campo<T>(base: u64, desp: *const u32) -> Option<T> {
    leer(base, unsafe { read_volatile(desp) } as u64)
}

#[inline(always)]
fn leer<T>(base: u64, desp: u64) -> Option<T> {
    if base == 0 {
        return None;
    }
    unsafe { bpf_probe_read_kernel((base + desp) as *const T) }.ok()
}

#[inline(always)]
fn ipv4(d: [u8; 4]) -> Remoto {
    let mut addr = [0u8; 16];
    addr[..4].copy_from_slice(&d);
    Remoto { addr, family: 4 }
}

#[inline(always)]
fn ipv6(addr: [u8; 16]) -> Remoto {
    Remoto { addr, family: 6 }
}

/// Remoto de un socket conectado. Si no lo está, no hay dato: no es lo mismo que haber
/// enviado a la dirección `0.0.0.0`, que es el propio equipo.
#[inline(always)]
fn remoto_del_socket(sk: u64) -> Remoto {
    let r = match campo::<u16>(sk, addr_of!(SK_FAMILIA)) {
        Some(AF_INET) => campo(sk, addr_of!(SK_DADDR)).map_or(SIN_DATO, ipv4),
        Some(AF_INET6) => campo(sk, addr_of!(SK_V6_DADDR)).map_or(SIN_DATO, ipv6),
        _ => SIN_DATO,
    };
    if r.addr == [0; 16] {
        SIN_DATO
    } else {
        r
    }
}

/// Destino de un envío UDP sin conectar: el que trae el propio mensaje (`sockaddr`).
#[inline(always)]
fn remoto_del_mensaje(msg: u64) -> Option<Remoto> {
    let nombre: u64 = campo(msg, addr_of!(MSG_NOMBRE))?;
    match leer::<u16>(nombre, 0)? {
        AF_INET => leer(nombre, 4).map(ipv4),
        AF_INET6 => leer(nombre, 8).map(ipv6),
        _ => None,
    }
}

/// Origen de un datagrama recibido, de su cabecera IP.
#[inline(always)]
fn remoto_del_paquete(skb: u64) -> Option<Remoto> {
    let cabeza: u64 = campo(skb, addr_of!(SKB_CABEZA))?;
    let red: u16 = campo(skb, addr_of!(SKB_RED))?;
    let ip = cabeza + red as u64;
    match leer::<u8>(ip, 0)? >> 4 {
        4 => leer(ip, 12).map(ipv4),
        6 => leer(ip, 8).map(ipv6),
        _ => None,
    }
}

/// `*p += v`, atómico: varios hilos de un proceso pueden hablar a la vez con el mismo
/// remoto. En ensamblador porque Rust no ofrece sumas atómicas para BPF (el destino declara
/// que no tiene CAS), aunque la instrucción existe desde siempre.
#[inline(always)]
fn sumar(p: *mut u64, v: u64) {
    if v > 0 {
        unsafe { core::arch::asm!("lock *(u64 *)({p} + 0) += {v}", p = in(reg) p, v = in(reg) v) };
    }
}

#[inline(always)]
fn acumular(v: *mut TrafficVal, rx: u64, tx: u64) {
    unsafe {
        sumar(&raw mut (*v).rx, rx);
        sumar(&raw mut (*v).tx, tx);
    }
}

#[inline(always)]
fn contar_en(mapa: &HashMap<FlowKey, TrafficVal>, k: &FlowKey, rx: u64, tx: u64) {
    if let Some(v) = mapa.get_ptr_mut(k) {
        return acumular(v, rx, tx);
    }
    if mapa
        .insert(k, &TrafficVal { rx, tx }, BPF_NOEXIST as u64)
        .is_ok()
    {
        if let Ok(nombre) = bpf_get_current_comm() {
            let _ = NOMBRES.insert(&k.tgid, &nombre, 0);
        }
        return;
    }
    // No se pudo crear: otro hilo la creó justo antes, o el mapa está lleno.
    if let Some(v) = mapa.get_ptr_mut(k) {
        acumular(v, rx, tx);
    } else if let Some(v) = SIN_SITIO.get_ptr_mut(0) {
        acumular(v, rx, tx);
    }
}

#[inline(always)]
fn contar(remoto: Remoto, rx: u64, tx: u64) {
    let k = FlowKey {
        tgid: (bpf_get_current_pid_tgid() >> 32) as u32,
        addr: remoto.addr,
        family: remoto.family as u8,
        _pad: [0; 3],
    };
    if ACTIVO.get(0).copied().unwrap_or(0) == 0 {
        contar_en(&TRAFICO_A, &k, rx, tx)
    } else {
        contar_en(&TRAFICO_B, &k, rx, tx)
    }
}

/// Qué mueve un socket, si es de los que se cuentan.
enum Clase {
    /// TCP, y lo que va encima de él.
    Flujo,
    Datagramas,
}

#[inline(always)]
fn clase(sk: u64) -> Option<Clase> {
    // Por aquí pasan también los sockets locales (AF_UNIX) y los de netlink, cuyos números
    // de protocolo son otros: primero, la familia.
    if !matches!(campo::<u16>(sk, addr_of!(SK_FAMILIA))?, AF_INET | AF_INET6) {
        return None;
    }
    match campo::<u16>(sk, addr_of!(SK_PROTOCOLO))? {
        TCP | MPTCP => Some(Clase::Flujo),
        UDP | UDPLITE => Some(Clase::Datagramas),
        _ => None,
    }
}

/// Ficha del hilo actual. La crea si no la tenía.
#[inline(always)]
fn ficha() -> Option<*mut Hilo> {
    let hilo = bpf_get_current_pid_tgid() as u32;
    if let Some(f) = HILOS.get_ptr_mut(&hilo) {
        return Some(f);
    }
    let nueva = Hilo {
        sk: 0,
        bytes: 0,
        remoto: SIN_DATO,
        acuse: 0,
        _pad: 0,
    };
    let _ = HILOS.insert(&hilo, &nueva, 0);
    HILOS.get_ptr_mut(&hilo)
}

/// ¿Le toca contar a esta copia? La primera, siempre, y deja acuse. La segunda, solo si no lo
/// encuentra; y lo recoge, para que no quede para la llamada siguiente.
#[inline(always)]
fn le_toca(ficha: Option<*mut Hilo>, primera: bool) -> bool {
    let Some(f) = ficha else { return primera };
    unsafe {
        if primera {
            (*f).acuse = 1;
            return true;
        }
        let habia = (*f).acuse == 1;
        (*f).acuse = 0;
        !habia
    }
}

#[inline(always)]
fn anotar_datagrama(sk: u64, remoto: Remoto, bytes: u32) {
    if let Some(f) = ficha() {
        unsafe {
            (*f).sk = sk;
            (*f).remoto = remoto;
            (*f).bytes = bytes;
        }
    }
}

/// Recoge lo que este hilo anotó sobre el datagrama de `sk` que acaba de mover.
#[inline(always)]
fn recoger_datagrama(ficha: Option<*mut Hilo>, sk: u64) -> Option<(Remoto, u64)> {
    let f = ficha?;
    unsafe {
        if (*f).sk != sk {
            return None;
        }
        (*f).sk = 0;
        Some(((*f).remoto, (*f).bytes as u64))
    }
}

/// `sock_send_length(struct sock *sk, int ret, int flags)`: terminó un envío.
#[inline(always)]
fn envio(ctx: &BtfTracePointContext, primera: bool) -> Option<()> {
    let (sk, ret) = unsafe {
        let sk: *const c_void = ctx.arg(0);
        let ret: i32 = ctx.arg(1);
        (sk as u64, ret)
    };
    let clase = clase(sk)?;
    let ficha = ficha();
    if !le_toca(ficha, primera) {
        return None;
    }
    let remoto = match clase {
        Clase::Flujo => remoto_del_socket(sk),
        // Se recoge aunque el envío fallara: no debe quedar para el siguiente.
        Clase::Datagramas => match recoger_datagrama(ficha, sk) {
            Some((remoto, _)) => remoto,
            None => remoto_del_socket(sk),
        },
    };
    if ret > 0 {
        contar(remoto, 0, ret as u64);
    }
    Some(())
}

/// `sock_recv_length(struct sock *sk, int ret, int flags)`: terminó una lectura.
#[inline(always)]
fn lectura(ctx: &BtfTracePointContext, primera: bool) -> Option<()> {
    let (sk, ret, flags) = unsafe {
        let sk: *const c_void = ctx.arg(0);
        let ret: i32 = ctx.arg(1);
        let flags: i32 = ctx.arg(2);
        (sk as u64, ret, flags)
    };
    // Mirar sin leer (o leer la cola de errores) no es recibir.
    if ret <= 0 || flags & (MSG_PEEK | MSG_ERRQUEUE) != 0 {
        return None;
    }
    let clase = clase(sk)?;
    let ficha = ficha();
    if !le_toca(ficha, primera) {
        return None;
    }
    let (remoto, bytes) = match clase {
        Clase::Flujo => (remoto_del_socket(sk), 0),
        // Lo que llegó por la red, aunque la app leyera menos: el resto se descarta.
        Clase::Datagramas => match recoger_datagrama(ficha, sk) {
            Some(d) => d,
            None => (remoto_del_socket(sk), 0),
        },
    };
    contar(remoto, bytes.max(ret as u64), 0);
    Some(())
}

#[btf_tracepoint(function = "sock_send_length")]
pub fn enviado(ctx: BtfTracePointContext) -> i32 {
    envio(&ctx, true);
    0
}

/// La segunda copia. Tiene que engancharse después: corren por orden.
#[btf_tracepoint(function = "sock_send_length")]
pub fn enviado_bis(ctx: BtfTracePointContext) -> i32 {
    envio(&ctx, false);
    0
}

#[btf_tracepoint(function = "sock_recv_length")]
pub fn recibido(ctx: BtfTracePointContext) -> i32 {
    lectura(&ctx, true);
    0
}

#[btf_tracepoint(function = "sock_recv_length")]
pub fn recibido_bis(ctx: BtfTracePointContext) -> i32 {
    lectura(&ctx, false);
    0
}

/// `ssize_t tcp_splice_read(struct socket *sock, loff_t *, struct pipe_inode_info *, size_t,
/// unsigned int)`
#[fexit(function = "tcp_splice_read")]
pub fn lectura_splice(ctx: FExitContext) -> i32 {
    let (sock, ret) = unsafe {
        let sock: *const c_void = ctx.arg(0);
        let ret: i64 = ctx.arg(5);
        (sock as u64, ret)
    };
    if ret > 0 {
        if let Some(sk) = campo::<u64>(sock, addr_of!(SOCKET_SK)) {
            contar(remoto_del_socket(sk), ret as u64, 0);
        }
    }
    0
}

/// `int udp_sendmsg(struct sock *sk, struct msghdr *msg, size_t len)`, y lo mismo en IPv6.
/// Solo si el mensaje trae destino: el de un socket conectado está en el socket.
#[inline(always)]
fn destino(ctx: &FEntryContext) {
    let (sk, msg) = unsafe {
        let sk: *const c_void = ctx.arg(0);
        let msg: *const c_void = ctx.arg(1);
        (sk as u64, msg as u64)
    };
    if let Some(remoto) = remoto_del_mensaje(msg) {
        anotar_datagrama(sk, remoto, 0);
    }
}

#[fentry(function = "udp_sendmsg")]
pub fn destino_udp4(ctx: FEntryContext) -> i32 {
    destino(&ctx);
    0
}

#[fentry(function = "udpv6_sendmsg")]
pub fn destino_udp6(ctx: FEntryContext) -> i32 {
    destino(&ctx);
    0
}

/// `void skb_consume_udp(struct sock *sk, struct sk_buff *skb, int len)`: la app acaba de
/// leer este datagrama. A la ENTRADA: al volver, el kernel ya liberó el paquete.
#[fentry(function = "skb_consume_udp")]
pub fn origen_udp(ctx: FEntryContext) -> i32 {
    let (sk, skb, len) = unsafe {
        let sk: *const c_void = ctx.arg(0);
        let skb: *const c_void = ctx.arg(1);
        let len: i32 = ctx.arg(2);
        (sk as u64, skb as u64, len)
    };
    // Con MSG_PEEK llega en negativo: el datagrama sigue en la cola.
    if len > 0 {
        let remoto = remoto_del_paquete(skb).unwrap_or_else(|| remoto_del_socket(sk));
        anotar_datagrama(sk, remoto, campo(skb, addr_of!(SKB_LARGO)).unwrap_or(0));
    }
    0
}

#[cfg(not(test))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[link_section = "license"]
#[no_mangle]
static LICENSE: [u8; 7] = *b"GPL v2\0";
