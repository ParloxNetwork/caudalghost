#!/usr/bin/env python3
"""Prueba del sensor: mueve cantidades conocidas de datos y exige la cifra EXACTA.

    sudo scripts/probar-sensor.py <ruta al caudalghostd>

Arranca un daemon aparte, con su propia base y su propio socket (no toca el instalado).
Cada caso corre en un proceso con nombre propio, a la vez que los demás, y dice cuántos
bytes envió y recibió según el kernel; luego se compara con lo que midió el daemon.

Son dos partes: que se cuente bien (por loopback) y que se cuente solo lo que sale del
equipo. La segunda monta redes de mentira (puentes y espacios de red con prefijo «cg») y las
quita al terminar. Mejor en una máquina virtual: si hay un CaudalGhost instalado, también
verá pasar estos datos.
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


def lanzar(*args, espacio=None):
    """Un proceso por caso, fuera del cgroup de la sesión: la app sale con su nombre."""
    cmd = [sys.executable, "-I", os.path.abspath(__file__), *map(str, args)]
    if espacio:
        cmd = ["ip", "netns", "exec", espacio] + cmd
    if shutil.which("systemd-run"):
        cmd = ["systemd-run", "--scope", "--quiet", "--collect"] + cmd
    return subprocess.Popen(cmd, stdout=subprocess.PIPE, text=True)


class Daemon:
    """El daemon a prueba, en su propia carpeta."""

    def __init__(self, ruta, extra):
        self.cmd = [ruta, *extra]

    def __enter__(self):
        self.carpeta = tempfile.mkdtemp(prefix="cg-sensor-")
        self.sock = f"{self.carpeta}/s.sock"
        self.registro = open(f"{self.carpeta}/log", "w+")
        propio = ["--db", f"{self.carpeta}/p.db", "--socket", self.sock, "--no-acl-active-users"]
        self.proceso = subprocess.Popen(self.cmd + propio, stderr=self.registro)
        for _ in range(50):
            if os.path.exists(self.sock):
                break
            time.sleep(0.1)
        assert pide(self.sock, {"cmd": "ping"})["ebpf"], "el sensor no cargó"
        time.sleep(2)
        return self

    def __exit__(self, *_):
        self.proceso.terminate()
        self.proceso.wait(10)
        self.registro.seek(0)
        claves = ("aviso", "no pud", "no caben", "error")
        avisos = [l for l in self.registro if any(c in l for c in claves)]
        if avisos:
            print("avisos del daemon:", *avisos, sep="\n  ")
        shutil.rmtree(self.carpeta)

    def medido(self):
        """{app: ([enviado, recibido], {hosts})} de lo que se ve en vivo."""
        time.sleep(6)
        r = {}
        for m in pide(self.sock, {"cmd": "snapshot", "seconds": 120})["samples"]:
            for f in m["flows"]:
                bytes_, hosts = r.setdefault(f["app"], ([0, 0], set()))
                bytes_[0] += f["tx"]
                bytes_[1] += f["rx"]
                hosts.add(f["host"])
        return r


def comparar(titulo, real, medido):
    """`real`: {caso: (enviado, recibido, hosts)}. Devuelve cuántos fallan."""
    print(f"\n{titulo:<20}{'enviado':>14}{'medido':>14}   {'recibido':>14}{'medido':>14}")
    fallos = 0
    for c, r in real.items():
        if r is None:
            print(f"{c:<20}(este kernel no lo ofrece)")
            continue
        tx, rx, ips = r
        (mtx, mrx), hosts = medido.get(f"cg-{c}"[:15], ([0, 0], set()))
        bien = (mtx, mrx) == (tx, rx) and hosts == set(ips)
        fallos += not bien
        print(f"{c:<20}{tx:>14}{mtx:>14}   {rx:>14}{mrx:>14}   {'ok' if bien else 'MAL'}")
        if not bien and (mtx, mrx) == (tx, rx):
            print(f"{'':<20}hosts: {sorted(hosts)[:4]} (esperado {sorted(ips)[:4]})")
    print(f"{len(real) - fallos} de {len(real)} casos exactos")
    return fallos


def probar_cuentas(daemon, extra):
    """Los datos van por loopback: el daemon tiene que contar también lo interno."""
    real = {}

    def correr(c):
        # Un hilo por caso: así cada proceso se recoge en cuanto termina, y el que muere
        # enseguida desaparece de /proc (un zombi sin recoger seguiría ahí).
        real[c] = json.loads(lanzar("--caso", c).communicate(timeout=60)[0].splitlines()[-1])

    with Daemon(daemon, ["--contar-interno", *extra]) as d:
        for h in [en_hilo(correr, c) for c in CASOS]:
            h.join()
        return comparar("cuentas", {c: real[c] for c in CASOS}, d.medido())


# (caso, desde dónde, a qué IP, dónde está esa IP, ¿es red?)
TOPOLOGIAS = [
    ("loopback", None, "127.0.0.1", None, False),
    ("ip-propia", None, "172.31.250.1", None, False),
    ("a-contenedor", None, "172.31.250.2", "cg-a", False),
    ("a-contenedor6", None, "fdca:cade::2", "cg-a", False),
    ("entre-conten", "cg-a", "172.31.250.3", "cg-b", False),
    ("conten-equipo", "cg-a", "172.31.250.1", None, False),
    ("afuera", None, "198.18.0.2", "cg-fuera", True),
    ("conten-afuera", "cg-a", "198.18.0.2", "cg-fuera", True),
    # Un puente con un túnel dentro es una red de verdad, aunque también tenga contenedores.
    ("puente-tunel", None, "172.31.251.2", "cg-lan", True),
]

# Contenedores `cg-a` y `cg-b` en un puente propio; `cg-fuera`, otra red a la que se llega
# por el equipo; `cg-lan`, en un puente que además tiene un túnel.
MONTAR = """
netns add cg-a; netns add cg-b; netns add cg-fuera; netns add cg-lan
link add cgbr0 type bridge; addr add 172.31.250.1/24 dev cgbr0; link set cgbr0 up
addr add fdca:cade::1/64 dev cgbr0 nodad
link add cgbr1 type bridge; addr add 172.31.251.1/24 dev cgbr1; link set cgbr1 up
link add cggre type gretap remote 192.0.2.1 local 192.0.2.2; link set cggre master cgbr1
link add cgv-a type veth peer name eth0 netns cg-a; link set cgv-a master cgbr0 up
link add cgv-b type veth peer name eth0 netns cg-b; link set cgv-b master cgbr0 up
link add cgv-l type veth peer name eth0 netns cg-lan; link set cgv-l master cgbr1 up
link add cgv-f type veth peer name eth0 netns cg-fuera; link set cgv-f up
addr add 198.18.0.1/30 dev cgv-f
-n cg-a addr add 172.31.250.2/24 dev eth0; -n cg-a link set eth0 up
-n cg-a addr add fdca:cade::2/64 dev eth0 nodad
-n cg-b addr add 172.31.250.3/24 dev eth0; -n cg-b link set eth0 up
-n cg-lan addr add 172.31.251.2/24 dev eth0; -n cg-lan link set eth0 up
-n cg-fuera addr add 198.18.0.2/30 dev eth0; -n cg-fuera link set eth0 up
-n cg-a route add default via 172.31.250.1
-n cg-fuera route add default via 198.18.0.1
"""
DESMONTAR = """
netns del cg-a; netns del cg-b; netns del cg-fuera; netns del cg-lan
link del cgbr0; link del cgbr1; link del cggre; link del cgv-f
"""
IDA, VUELTA = 300 * K, 70 * K


def ip(ordenes, exigir):
    for o in ordenes.replace("\n", ";").split(";"):
        if o.strip():
            subprocess.run(["ip", *o.split()], check=exigir, stderr=None if exigir else subprocess.DEVNULL)


def servidor(ip_):
    s = socket.create_server((ip_, 0), family=socket.AF_INET6 if ":" in ip_ else socket.AF_INET)
    print(s.getsockname()[1], flush=True)
    a, _ = s.accept()
    leer_todo(a)
    a.sendall(bytes(VUELTA))
    a.close()


def cliente(ip_, puerto):
    c = socket.create_connection((ip_, puerto), 10)
    c.sendall(bytes(IDA))
    c.shutdown(socket.SHUT_WR)
    return leer_todo(c)


def probar_que_es_red(daemon, extra):
    ip(DESMONTAR, False)
    reenvio = "/proc/sys/net/ipv4/ip_forward"
    antes = open(reenvio).read()
    real = {}
    try:
        with Daemon(daemon, extra) as d:
            ip(MONTAR, True)  # con el daemon ya en marcha: debe enterarse de las redes nuevas
            open(reenvio, "w").write("1")
            time.sleep(3)

            def correr(caso, desde, a_ip, en, es_red):
                srv = lanzar("--servidor", caso, a_ip, espacio=en)
                puerto = srv.stdout.readline().strip()
                cli = lanzar("--cliente", caso, a_ip, puerto, espacio=desde)
                recibido = int(cli.communicate(timeout=60)[0])
                srv.wait(10)
                assert recibido == VUELTA, f"{caso}: la red de mentira no funciona"
                real[caso] = (IDA, VUELTA, {a_ip}) if es_red else (0, 0, set())

            for h in [en_hilo(correr, *t) for t in TOPOLOGIAS]:
                h.join()
            medido = d.medido()
            fallos = comparar("¿es red?", {t[0]: real[t[0]] for t in TOPOLOGIAS}, medido)
            # Los servidores son procesos de este equipo hablando con el equipo: nada.
            colados = sorted(a for a in medido if a.startswith("cs-"))
            if colados:
                print("MAL: se contó tráfico interno de", *colados)
            return fallos + len(colados)
    finally:
        ip(DESMONTAR, False)
        open(reenvio, "w").write(antes)


def nombrar(nombre):
    with open("/proc/self/comm", "w") as f:
        f.write(nombre)


if __name__ == "__main__":
    orden = sys.argv[1] if len(sys.argv) > 1 else ""
    if orden == "--caso":
        caso = sys.argv[2]
        nombrar(f"cg-{caso}")
        r = CASOS[caso]()
        print(json.dumps(r and [r[0], r[1], sorted(r[2])]), flush=True)
        if caso == "corto":
            os._exit(0)
        time.sleep(5)  # sigue vivo para que el daemon pueda leer su nombre en /proc
    elif orden == "--servidor":
        nombrar(f"cs-{sys.argv[2]}")
        servidor(sys.argv[3])
    elif orden == "--cliente":
        nombrar(f"cg-{sys.argv[2]}")
        print(cliente(sys.argv[3], int(sys.argv[4])), flush=True)
        time.sleep(5)
    elif not orden or os.geteuid() != 0:
        sys.exit(__doc__)
    else:
        t0 = time.time()
        fallos = probar_cuentas(orden, sys.argv[2:]) + probar_que_es_red(orden, sys.argv[2:])
        print(f"\n{'TODO EXACTO' if not fallos else f'{fallos} FALLOS'} · kernel "
              f"{os.uname().release} · {time.time() - t0:.0f} s")
        sys.exit(bool(fallos))
