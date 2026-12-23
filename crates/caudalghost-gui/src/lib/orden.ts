// Orden de las tarjetas: por bajada, subida o total, en los dos sentidos.
export type Campo = 'rx' | 'tx' | 'total';
export interface Orden { campo: Campo; asc: boolean; }

/** El de siempre: de mayor a menor por total. */
export const ORDEN: Orden = { campo: 'total', asc: false };

type Fila = { rx: number; tx: number; suma?: boolean; name?: string; app?: string; host?: string; iface?: string };
const nombre = (r: Fila) => r.name ?? r.app ?? r.host ?? r.iface ?? '';

/** El dato de la fila por el que se ordena. */
export const valor = (r: { rx: number; tx: number }, campo: Campo): number =>
  campo === 'total' ? r.rx + r.tx : r[campo];

/** Clic en una columna: la elige, de mayor a menor; si ya era la elegida, invierte el sentido. */
export const alternar = (o: Orden, campo: Campo): Orden => ({ campo, asc: o.campo === campo && !o.asc });

/**
 * Copia ordenada. Lo que no suma en el total va siempre al final. Los empates van por
 * nombre: en vivo hay muchos ceros, y sin eso cambiarían de sitio en cada refresco.
 */
export const ordenar = <T extends Fila>(filas: T[], o: Orden): T[] =>
  [...filas].sort((a, b) =>
    Number(b.suma !== false) - Number(a.suma !== false)
    || (valor(a, o.campo) - valor(b, o.campo)) * (o.asc ? 1 : -1)
    || (nombre(a) < nombre(b) ? -1 : nombre(a) > nombre(b) ? 1 : 0));
