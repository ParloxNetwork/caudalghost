import { ORDEN, ordenar, valor, type Campo } from './orden';

export interface SeriePoint { ts: number; rx: number; tx: number; }
export interface TotalRow { iface: string; rx: number; tx: number; }
export interface AppRow { app: string; rx: number; tx: number; }

/** Fila de un desglose. `suma: false` = se lista, pero no cuenta en el total. */
export interface Item { name: string; rx: number; tx: number; suma?: boolean; }

/**
 * Las `limit` primeras filas en el orden pedido, con su % sobre TODO el rango (no solo sobre
 * las visibles). El % es del mismo dato por el que se ordena: por subida, el de la subida.
 * Las que no suman van al final y sin porcentaje.
 */
export function withPct(items: Item[], limit = 10, orden = ORDEN) {
  const suma = (r: Item) => r.suma !== false;
  const peso = (r: Item) => valor(r, orden.campo);
  const total = items.filter(suma).reduce((s, r) => s + peso(r), 0);
  return ordenar(items, orden)
    .slice(0, limit)
    .map((r) => ({ ...r, pct: !suma(r) ? null : total > 0 ? (peso(r) / total) * 100 : 0 }));
}

/** Parte del total (%) que mueven las filas que no caben entre las `visibles`. */
export const restoPct = (items: Item[], visibles: { pct: number | null }[], campo: Campo): number =>
  items.some((r) => valor(r, campo) > 0) ? 100 - visibles.reduce((s, r) => s + (r.pct ?? 0), 0) : 0;

/** Interfaces como filas de desglose; el loopback solo con `showAll`. */
export const ifaceItems = (total: TotalRow[], suman: string[], showAll: boolean): Item[] =>
  total.filter((t) => showAll || t.iface !== 'lo')
    .map((t) => ({ name: t.iface, rx: t.rx, tx: t.tx, suma: suman.includes(t.iface) }));

/** Vacía las listas del estado histórico in-place (para no dejar datos stale al cambiar de rango). */
export function resetHistory(h: { series: unknown[]; total: unknown[]; suman: string[]; red: { rx: number; tx: number }; apps: unknown[]; hosts: unknown[] }): void {
  h.series = [];
  h.total = [];
  h.suman = [];
  h.red = { rx: 0, tx: 0 };
  h.apps = [];
  h.hosts = [];
}

/** Token de rango de fechas, o null si el rango es inválido (falta fecha o desde > hasta). */
export function rangeToken(desde: string, hasta: string): string | null {
  if (!desde || !hasta || desde > hasta) return null; // ISO YYYY-MM-DD compara cronológicamente
  return `rango:${desde}:${hasta}`;
}

/** Etiqueta legible del rango activo para el encabezado. */
export function prettyRangeLabel(token: string, ranges: { token: string; label: string }[]): string {
  const chip = ranges.find((r) => r.token === token);
  if (chip) return chip.label;
  if (token.startsWith('dia:')) return token.slice(4);
  if (token.startsWith('rango:')) return token.slice(6).replace(':', ' – ');
  return token;
}
