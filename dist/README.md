# Archivos de sistema de CaudalGhost

Qué instala el paquete, dónde y para qué.

| Archivo | Se instala en | Qué hace |
|---|---|---|
| `systemd/caudalghostd.service` | `/usr/lib/systemd/system/` | Corre el daemon como usuario `caudalghost`, solo con `CAP_BPF` y `CAP_PERFMON` (sin root), en un entorno aislado que no puede abrir sockets de red. |
| `systemd/server-acl-off.conf` | `/usr/lib/systemd/system/caudalghostd.service.d/` | Solo en la edición servidor: limita la consulta a los miembros del grupo `caudalghost`. |
| `sysusers.d/caudalghost.conf` | `/usr/lib/sysusers.d/` | Crea el usuario y el grupo de sistema `caudalghost`. |
| `polkit/10-caudalghost-resolved.rules` | `/usr/share/polkit-1/rules.d/` | Permite a ese usuario una única acción: leer las respuestas de systemd-resolved, para mostrar nombres de host en vez de IPs. |
| `applications/caudalghost-gui.desktop` | `/usr/share/applications/` | Entrada del menú (edición escritorio). |
| `metainfo/net.parlox.caudalghost.metainfo.xml` | `/usr/share/metainfo/` | Ficha para las tiendas de software (edición escritorio). |

El histórico vive en `/var/lib/caudalghost/`. `apt remove` lo conserva; `apt purge` lo borra.

Privilegios: solo hacen falta para instalar. En el uso diario no se necesita sudo.

## Validar cambios en estos archivos

- `systemd-analyze verify systemd/caudalghostd.service` (fuera de un sistema con el paquete instalado avisa de que falta `ExecStart`: es normal).
- `systemd-analyze security --offline=true systemd/caudalghostd.service` da el nivel de exposición.
- `appstreamcli validate metainfo/net.parlox.caudalghost.metainfo.xml` y `desktop-file-validate applications/caudalghost-gui.desktop`.
- `node --check - < polkit/10-caudalghost-resolved.rules` revisa la sintaxis de la regla (es JavaScript; por stdin, porque Node no reconoce la extensión).
