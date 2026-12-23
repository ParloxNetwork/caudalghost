#![no_std]
#![no_main]
#![feature(asm_experimental_arch)]

//! Sensor: cuenta los bytes TCP y UDP que cada proceso envía y recibe, una sola vez.
//!
//! Se engancha donde cada llamada de usuario pasa UNA vez y al volver, cuando el kernel ya
//! dijo cuántos bytes aceptó o entregó:
//!
//! - `inet_sendmsg` / `inet6_sendmsg`: todo envío TCP y UDP (`send`, `sendfile`, `splice`,
//!   io_uring, kTLS). Un socket IPv6 que habla con una IPv4 solo pasa por la segunda.
//! - `inet_recvmsg` / `inet6_recvmsg` y `tcp_splice_read`: toda lectura TCP.
//! - `skb_consume_udp`: cada datagrama UDP leído, con su IP de origen.
//!
//! Contar a la entrada inflaba las cifras: un envío a medias se cuenta entero y otra vez al
//! reintentarlo; una lectura con `MSG_PEEK` cuenta lo que solo se miró.
//!
//! Quedan fuera caminos poco comunes que se saltan el socket: `TCP_ZEROCOPY_RECEIVE`,
//! io_uring zcrx y `splice` desde kTLS.

use aya_ebpf::{
    bindings::BPF_NOEXIST,
    helpers::{bpf_get_current_comm, bpf_get_current_pid_tgid, bpf_probe_read_kernel},
    macros::{fentry, fexit, map},
    maps::{Array, HashMap, LruHashMap},
    programs::{FEntryContext, FExitContext},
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
/// Bytes que no cupieron (mapa lleno). El daemon avisa: no se pierde nada en silencio.
#[map]
static PERDIDOS: Array<u64> = Array::with_max_entries(1, 0);
/// Nombre de cada proceso, por si muere antes de que el daemon lo busque en /proc.
#[map]
static NOMBRES: LruHashMap<u32, [u8; 16]> = LruHashMap::with_max_entries(MAX_NOMBRES, 0);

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

/// Remoto de un flujo: la dirección (IPv4 en los 4 primeros bytes) y 4, 6 o 0 (sin dato).
type Remoto = ([u8; 16], u8);
const SIN_DATO: Remoto = ([0; 16], 0);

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
    let mut a = [0u8; 16];
    a[..4].copy_from_slice(&d);
    (a, 4)
}

/// Remoto de un socket conectado.
#[inline(always)]
fn remoto_del_socket(sk: u64) -> Remoto {
    match campo::<u16>(sk, addr_of!(SK_FAMILIA)) {
        Some(AF_INET) => campo(sk, addr_of!(SK_DADDR)).map_or(SIN_DATO, ipv4),
        Some(AF_INET6) => campo(sk, addr_of!(SK_V6_DADDR)).map_or(SIN_DATO, |d| (d, 6)),
        _ => SIN_DATO,
    }
}

/// Destino de un envío UDP sin conectar: el que trae el propio mensaje (`sockaddr`).
#[inline(always)]
fn remoto_del_mensaje(msg: u64) -> Option<Remoto> {
    let nombre: u64 = campo(msg, addr_of!(MSG_NOMBRE))?;
    match leer::<u16>(nombre, 0)? {
        AF_INET => leer(nombre, 4).map(ipv4),
        AF_INET6 => leer(nombre, 8).map(|d| (d, 6)),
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
        6 => leer(ip, 8).map(|d| (d, 6)),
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
    } else if let Some(p) = PERDIDOS.get_ptr_mut(0) {
        sumar(p, rx + tx);
    }
}

#[inline(always)]
fn contar((addr, family): Remoto, rx: u64, tx: u64) {
    let k = FlowKey {
        tgid: (bpf_get_current_pid_tgid() >> 32) as u32,
        addr,
        family,
        _pad: [0; 3],
    };
    if ACTIVO.get(0).copied().unwrap_or(0) == 0 {
        contar_en(&TRAFICO_A, &k, rx, tx)
    } else {
        contar_en(&TRAFICO_B, &k, rx, tx)
    }
}

/// `int inet_sendmsg(struct socket *sock, struct msghdr *msg, size_t size)`
#[inline(always)]
fn enviado(ctx: &FExitContext) -> Option<()> {
    let (sock, msg, ret) = unsafe {
        let sock: *const c_void = ctx.arg(0);
        let msg: *const c_void = ctx.arg(1);
        let ret: i32 = ctx.arg(3);
        (sock as u64, msg as u64, ret)
    };
    if ret <= 0 {
        return None;
    }
    let sk: u64 = campo(sock, addr_of!(SOCKET_SK))?;
    let remoto = match campo::<u16>(sk, addr_of!(SK_PROTOCOLO))? {
        TCP | MPTCP => remoto_del_socket(sk),
        UDP | UDPLITE => remoto_del_mensaje(msg).unwrap_or_else(|| remoto_del_socket(sk)),
        _ => return None,
    };
    contar(remoto, 0, ret as u64);
    Some(())
}

/// `int inet_recvmsg(struct socket *sock, struct msghdr *msg, size_t size, int flags)`
#[inline(always)]
fn leido(ctx: &FExitContext) -> Option<()> {
    let (sock, flags, ret) = unsafe {
        let sock: *const c_void = ctx.arg(0);
        let flags: i32 = ctx.arg(3);
        let ret: i32 = ctx.arg(4);
        (sock as u64, flags, ret)
    };
    // Mirar sin leer (o leer la cola de errores) no es recibir.
    if ret <= 0 || flags & (MSG_PEEK | MSG_ERRQUEUE) != 0 {
        return None;
    }
    leido_tcp(sock, ret as u64)
}

#[inline(always)]
fn leido_tcp(sock: u64, bytes: u64) -> Option<()> {
    let sk: u64 = campo(sock, addr_of!(SOCKET_SK))?;
    // UDP se cuenta en `skb_consume_udp`, que además sabe de quién vino.
    if matches!(campo::<u16>(sk, addr_of!(SK_PROTOCOLO))?, TCP | MPTCP) {
        contar(remoto_del_socket(sk), bytes, 0);
    }
    Some(())
}

#[fexit(function = "inet_sendmsg")]
pub fn envio_ipv4(ctx: FExitContext) -> i32 {
    enviado(&ctx);
    0
}

#[fexit(function = "inet6_sendmsg")]
pub fn envio_ipv6(ctx: FExitContext) -> i32 {
    enviado(&ctx);
    0
}

#[fexit(function = "inet_recvmsg")]
pub fn lectura_ipv4(ctx: FExitContext) -> i32 {
    leido(&ctx);
    0
}

#[fexit(function = "inet6_recvmsg")]
pub fn lectura_ipv6(ctx: FExitContext) -> i32 {
    leido(&ctx);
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
        leido_tcp(sock, ret as u64);
    }
    0
}

/// `void skb_consume_udp(struct sock *sk, struct sk_buff *skb, int len)`
///
/// A la ENTRADA: al volver, el kernel ya liberó el paquete y su IP sería basura.
#[fentry(function = "skb_consume_udp")]
pub fn lectura_udp(ctx: FEntryContext) -> i32 {
    let (sk, skb, len) = unsafe {
        let sk: *const c_void = ctx.arg(0);
        let skb: *const c_void = ctx.arg(1);
        let len: i32 = ctx.arg(2);
        (sk as u64, skb as u64, len)
    };
    // Con MSG_PEEK llega en negativo: el datagrama sigue en la cola.
    if len > 0 {
        // Lo que llegó por la red, aunque la app leyera menos: el resto se descarta.
        let bytes = campo::<u32>(skb, addr_of!(SKB_LARGO)).map_or(len as u64, |l| l as u64);
        let remoto = remoto_del_paquete(skb).unwrap_or_else(|| remoto_del_socket(sk));
        contar(remoto, bytes.max(len as u64), 0);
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
