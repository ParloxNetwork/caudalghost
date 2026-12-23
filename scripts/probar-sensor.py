#!/usr/bin/env python3
"""Prueba del sensor: mueve cantidades conocidas de datos y exige la cifra EXACTA.

    sudo scripts/probar-sensor.py <ruta al caudalghostd>

Arranca un daemon aparte, con su propia base y su propio socket (no toca el instalado).
Cada caso corre en un proceso con nombre propio, a la vez que los demás, y dice cuántos
bytes envió y recibió según el kernel; luego se compara con lo que midió el daemon.
"""
import ctypes
import json
import os
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

K = 1024
IP4, IP6, IP4_EN_6 = "127.0.0.1", "::1", "::ffff:127.0.0.1"


def par_tcp(ip=IP4, familia=socket.AF_INET, proto=0):
    """(cliente, servidor) ya conectados."""
    s = socket.socket(familia, socket.SOCK_STREAM, proto)
    if familia == socket.AF_INET6:
        s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
    s.bind((ip, 0))
    s.listen(8)
    c = socket.socket(familia, socket.SOCK_STREAM, proto)
    c.connect(s.getsockname()[:2])
    a, _ = s.accept()
    s.close()
    return c, a


def en_hilo(f, *a):
    h = threading.Thread(target=f, args=a)
    h.start()
    return h


def leer_todo(s, trozo=65536):
    n = 0
    while d := s.recv(trozo):
        n += len(d)
    return n


def goteo(c, veces=16, trozo=16 * K):
    for _ in range(veces):
        c.sendall(bytes(trozo))
        time.sleep(0.01)
    c.shutdown(socket.SHUT_WR)


# Cada caso devuelve (enviado, recibido, remotos esperados).
def tcp_ida_y_vuelta():
    c, a = par_tcp()
    h = en_hilo(goteo, c)
    n = leer_todo(a)
    a.sendall(bytes(100 * K))
    a.close()
    m = leer_todo(c)
    h.join()
    return 256 * K + 100 * K, n + m, {IP4}


def tcp_envio_parcial():
    """Pide enviar todo lo que falta; el kernel acepta un trozo cada vez."""
    c, a = par_tcp()
    c.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 32 * K)
    c.setblocking(False)
    total, leido = 512 * K, []
    h = en_hilo(lambda: leido.append(leer_todo(a, 8 * K)))
    datos, i = memoryview(bytes(total)), 0
    while i < total:
        select.select([], [c], [])
        try:
            i += c.send(datos[i:])
        except BlockingIOError:
            pass
    c.shutdown(socket.SHUT_WR)
    h.join()
    return total, leido[0], {IP4}


def tcp_espera_el_bloque():
    c, a = par_tcp()
    h = en_hilo(goteo, c)
    n = len(a.recv(256 * K, socket.MSG_WAITALL))
    h.join()
    return 256 * K, n, {IP4}


def tcp_mira_antes_de_leer():
    c, a = par_tcp()
    h = en_hilo(goteo, c)
    n = 0
    while d := a.recv(16 * K, socket.MSG_PEEK):
        a.recv(16 * K, socket.MSG_PEEK)
        n += len(a.recv(len(d)))
    h.join()
    return 256 * K, n, {IP4}


def tcp_ipv6():
    c, a = par_tcp(IP6, socket.AF_INET6)
    h = en_hilo(goteo, c)
    n = leer_todo(a)
    h.join()
    return 256 * K, n, {IP6}


def tcp_ipv4_en_socket_ipv6():
    c, a = par_tcp(IP4_EN_6, socket.AF_INET6)
    h = en_hilo(goteo, c)
    n = leer_todo(a)
    h.join()
    return 256 * K, n, {IP4}


def tcp_multicamino():
    try:
        c, a = par_tcp(proto=262)  # IPPROTO_MPTCP
    except OSError:
        return None
    h = en_hilo(goteo, c)
    n = leer_todo(a)
    h.join()
    return 256 * K, n, {IP4}


def con_archivo(f):
    with tempfile.TemporaryFile() as t:
        t.write(bytes(300 * K))
        t.flush()
        return f(t.fileno())


def sendfile():
    def f(fd):
        c, a = par_tcp()
        h = en_hilo(lambda: (os.sendfile(c.fileno(), fd, 0, 300 * K), c.shutdown(socket.SHUT_WR)))
        n = leer_todo(a)
        h.join()
        return 300 * K, n, {IP4}

    return con_archivo(f)


def splice():
    """Del socket a una tubería, y de la tubería a otro socket: como un proxy."""
    c, a = par_tcp()
    d, b = par_tcp()
    h = en_hilo(goteo, c)
    salida = []
    g = en_hilo(lambda: salida.append(leer_todo(b)))
    r, w = os.pipe()
    n = 0
    while k := os.splice(a.fileno(), w, 65536):
        n += k
        while k:
            k -= os.splice(r, d.fileno(), k)
    d.shutdown(socket.SHUT_WR)
    h.join()
    g.join()
    return 256 * K + n, n + salida[0], {IP4}


def par_udp(familia, ip):
    a, b = (socket.socket(familia, socket.SOCK_DGRAM) for _ in range(2))
    for s in (a, b):
        if familia == socket.AF_INET6:
            s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
        s.bind((ip, 0))
    return a, b


def udp(familia, ip, conectado, remoto):
    def f():
        a, b = par_udp(familia, ip)
        if conectado:
            a.connect(b.getsockname()[:2])
            b.connect(a.getsockname()[:2])
        n = m = 0
        for _ in range(300):
            n += a.send(bytes(1000)) if conectado else a.sendto(bytes(1000), b.getsockname()[:2])
            m += len(b.recvfrom(65535)[0])
        return n, m, {remoto}

    return f


def udp_leido_a_medias():
    """La app lee 100 de cada 1500 bytes: por la red llegaron los 1500."""
    a, b = par_udp(socket.AF_INET, IP4)
    n = 0
    for _ in range(100):
        n += a.sendto(bytes(1500), b.getsockname())
        b.recvfrom(100)
    return n, n, {IP4}


def udp_mira_antes_de_leer():
    a, b = par_udp(socket.AF_INET, IP4)
    n = m = 0
    for _ in range(100):
        n += a.sendto(bytes(1000), b.getsockname())
        b.recvfrom(65535, socket.MSG_PEEK)
        m += len(b.recvfrom(65535)[0])
    return n, m, {IP4}


def udp_envio_fallido():
    """Lo que el kernel rechaza (aquí, por demasiado grande) no se envió."""
    a, b = par_udp(socket.AF_INET, IP4)
    for _ in range(50):
        try:
            a.sendto(bytes(65_520), b.getsockname())
        except OSError:
            pass
    n = a.sendto(bytes(10), b.getsockname())
    return n, len(b.recv(100)), {IP4}


def muchos_hilos():
    """Ocho hilos con el mismo remoto a la vez: las sumas no se pisan."""
    total = [0, 0]
    candado = threading.Lock()

    def uno():
        c, a = par_tcp()
        h = en_hilo(goteo, c, 400, 1000)
        n = leer_todo(a, 700)
        h.join()
        with candado:
            total[0] += 400 * 1000
            total[1] += n

    hs = [en_hilo(uno) for _ in range(8)]
    for h in hs:
        h.join()
    return total[0], total[1], {IP4}


def muchos_remotos():
    a, b = par_udp(socket.AF_INET, "0.0.0.0")
    puerto, n, m, ips = b.getsockname()[1], 0, 0, set()
    for i in range(600):
        ip = f"127.0.{i // 250}.{i % 250 + 1}"
        n += a.sendto(bytes(500), (ip, puerto))
        d, (origen, _) = b.recvfrom(65535)
        m += len(d)
        ips |= {ip, origen}
    return n, m, ips


def sin_parar():
    """Siete segundos a toda velocidad: cruza varios turnos de mapa sin perder un byte."""
    c, a = par_tcp()
    fin, n = time.time() + 7, [0]

    def envia():
        d = bytes(256 * K)
        while time.time() < fin:
            n[0] += c.send(d)
        c.shutdown(socket.SHUT_WR)

    h = en_hilo(envia)
    m = leer_todo(a, 1 << 20)
    h.join()
    return n[0], m, {IP4}


def proceso_corto():
    """Termina antes de que nadie pueda buscarlo en /proc."""
    a, b = par_udp(socket.AF_INET, IP4)
    n = a.sendto(bytes(5000), b.getsockname())
    return n, len(b.recv(65535)), {IP4}


CASOS = {
    "tcp-normal": tcp_ida_y_vuelta,
    "tcp-parcial": tcp_envio_parcial,
    "tcp-waitall": tcp_espera_el_bloque,
    "tcp-peek": tcp_mira_antes_de_leer,
    "tcp-ipv6": tcp_ipv6,
    "tcp-mapeada": tcp_ipv4_en_socket_ipv6,
    "mptcp": tcp_multicamino,
    "sendfile": sendfile,
    "splice": splice,
    "udp4-conect": udp(socket.AF_INET, IP4, True, IP4),
    "udp4-suelto": udp(socket.AF_INET, IP4, False, IP4),
    "udp6-conect": udp(socket.AF_INET6, IP6, True, IP6),
    "udp6-suelto": udp(socket.AF_INET6, IP6, False, IP6),
    "udp-mapeada": udp(socket.AF_INET6, IP4_EN_6, False, IP4),
    "udp-a-medias": udp_leido_a_medias,
    "udp-peek": udp_mira_antes_de_leer,
    "udp-fallido": udp_envio_fallido,
    "hilos": muchos_hilos,
    "remotos": muchos_remotos,
    "sin-parar": sin_parar,
    "corto": proceso_corto,
}


def pide(sock, peticion):
    with socket.socket(socket.AF_UNIX) as s:
        s.connect(sock)
        s.sendall((json.dumps(peticion) + "\n").encode())
        return json.loads(s.makefile().readline())


def lanzar(caso):
    """Un proceso por caso, fuera del cgroup de la sesión: la app sale con su nombre."""
    cmd = [sys.executable, "-I", os.path.abspath(__file__), "--caso", caso]
    if shutil.which("systemd-run"):
        cmd = ["systemd-run", "--scope", "--quiet", "--collect"] + cmd
    return subprocess.Popen(cmd, stdout=subprocess.PIPE, text=True)


def main(daemon, extra):
    carpeta = tempfile.mkdtemp(prefix="cg-sensor-")
    sock = f"{carpeta}/s.sock"
    registro = open(f"{carpeta}/log", "w+")
    d = subprocess.Popen(
        [daemon, "--db", f"{carpeta}/p.db", "--socket", sock, "--no-acl-active-users", *extra],
        stderr=registro,
    )
    fallos = 0
    try:
        for _ in range(50):
            if os.path.exists(sock):
                break
            time.sleep(0.1)
        assert pide(sock, {"cmd": "ping"})["ebpf"], "el sensor no cargó"
        time.sleep(2)
        t0 = time.time()
        real = {}

        def correr(c):
            # Un hilo por caso: así cada proceso se recoge en cuanto termina, y el que muere
            # enseguida desaparece de /proc (un zombi sin recoger seguiría ahí).
            real[c] = json.loads(lanzar(c).communicate(timeout=60)[0].splitlines()[-1])

        for h in [en_hilo(correr, c) for c in CASOS]:
            h.join()
        time.sleep(6)
        medido, remotos = {}, {}
        muestras = pide(sock, {"cmd": "snapshot", "seconds": 120})["samples"]
        for m in muestras:
            for f in m["flows"]:
                x = medido.setdefault(f["app"], [0, 0])
                x[0] += f["tx"]
                x[1] += f["rx"]
                remotos.setdefault(f["app"], set()).add(f["host"])
        print(f"{'caso':<14}{'enviado':>14}{'medido':>14}   {'recibido':>14}{'medido':>14}")
        for c in CASOS:
            r = real[c]
            if r is None:
                print(f"{c:<14}(este kernel no lo ofrece)")
                continue
            tx, rx, ips = r
            mtx, mrx = medido.get(f"cg-{c}", [0, 0])
            bien = (mtx, mrx) == (tx, rx) and remotos.get(f"cg-{c}") == set(ips)
            fallos += not bien
            print(f"{c:<14}{tx:>14}{mtx:>14}   {rx:>14}{mrx:>14}   {'ok' if bien else 'MAL'}")
            if not bien and (mtx, mrx) == (tx, rx):
                print(f"{'':<14}remotos: {sorted(remotos.get(f'cg-{c}', set()))[:4]} (esperado {sorted(ips)[:4]})")
        print(f"\n{len(real) - fallos} de {len(real)} casos exactos · kernel {os.uname().release} · {time.time() - t0:.0f} s")
    finally:
        d.terminate()
        d.wait(10)
        registro.seek(0)
        avisos = [l for l in registro if "aviso" in l or "no pud" in l or "no cup" in l or "error" in l]
        if avisos:
            print("avisos del daemon:", *avisos, sep="\n  ")
        shutil.rmtree(carpeta)
    return 1 if fallos else 0


if __name__ == "__main__":
    if sys.argv[1:2] == ["--caso"]:
        caso = sys.argv[2]
        with open("/proc/self/comm", "w") as f:
            f.write(f"cg-{caso}")
        r = CASOS[caso]()
        print(json.dumps(r and [r[0], r[1], sorted(r[2])]), flush=True)
        if caso == "corto":
            os._exit(0)
        time.sleep(5)  # sigue vivo para que el daemon pueda leer su nombre en /proc
    elif len(sys.argv) < 2 or os.geteuid() != 0:
        sys.exit(__doc__)
    else:
        sys.exit(main(sys.argv[1], sys.argv[2:]))
