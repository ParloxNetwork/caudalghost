#!/usr/bin/env bash
# Test de debian/postrm: `apt purge` borra el histórico; `apt remove` y las
# actualizaciones, no; y nunca si sigue instalada la otra edición (escritorio y
# servidor comparten la base). El script lleva rutas absolutas y corre como root, así
# que aquí se ejecuta una copia con esas rutas apuntando a un directorio temporal.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
POSTRM="$ROOT/crates/caudalghostd/debian/postrm"

fail=0
# $1=descripción $2=argumento de dpkg $3=¿queda el daemon de la otra edición? $4=esperado
caso() {
  local tmp base res
  tmp="$(mktemp -d)"
  base="$tmp/var/lib/caudalghost"
  mkdir -p "$base" "$tmp/var/lib/otra-app" "$tmp/usr/sbin"
  touch "$base/caudal.db" "$base/caudal.db-wal"
  [ "$3" = si ] && touch "$tmp/usr/sbin/caudalghostd"
  sed -e "s#/var/lib/#$tmp/var/lib/#g" -e "s#/usr/sbin/#$tmp/usr/sbin/#g" "$POSTRM" > "$tmp/postrm"
  sh "$tmp/postrm" "$2" >/dev/null 2>&1 || res=error
  if [ -z "${res:-}" ]; then [ -e "$base/caudal.db" ] && res=conserva || res=borra; fi
  [ -d "$tmp/var/lib/otra-app" ] || res="borró de más"
  if [ "$res" = "$4" ]; then echo "OK   $1"; else echo "FAIL $1 — $res (esperado: $4)"; fail=1; fi
  rm -rf "$tmp"
}

# Un archivo que no es nuestro (una copia que guardó el administrador) sobrevive.
ajeno() {
  local tmp; tmp="$(mktemp -d)"; mkdir -p "$tmp/var/lib/caudalghost"
  touch "$tmp/var/lib/caudalghost/"{caudal.db,caudal.db.lock,copia-mia.tar} \
    "$tmp/var/lib/caudalghost/caudal.db.corrupt"{,-20261223-101500,-20261223-101500-wal}
  sed -e "s#/var/lib/#$tmp/var/lib/#g" -e "s#/usr/sbin/#$tmp/usr/sbin/#g" "$POSTRM" | sh -s purge >/dev/null 2>&1
  if [ "$(ls "$tmp/var/lib/caudalghost" 2>/dev/null)" = "copia-mia.tar" ]; then echo "OK   purge no toca archivos ajenos"
  else echo "FAIL purge no toca archivos ajenos — queda: [$(ls "$tmp/var/lib/caudalghost" 2>/dev/null | tr '\n' ' ')]"; fail=1; fi
  rm -rf "$tmp"
}

ajeno
caso "purge borra el histórico"                      purge          no borra
caso "purge con la otra edición instalada lo respeta" purge          si conserva
caso "remove lo conserva"                            remove         no conserva
caso "una actualización lo conserva"                 upgrade        si conserva
caso "una instalación abortada lo conserva"          abort-install  no conserva

[ "$fail" -eq 0 ] && echo "== test-postrm: TODO VERDE ==" || echo "== test-postrm: FALLOS =="
exit "$fail"
