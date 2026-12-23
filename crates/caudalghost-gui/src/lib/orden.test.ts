import { expect, test } from 'vitest';
import { ORDEN, alternar, ordenar, valor } from './orden';
import { topApps, topHosts, ifaceRows, type Sample } from './live-derive';
import { withPct } from './history-derive';

const F = [
  { name: 'baja', rx: 100, tx: 1 },
  { name: 'sube', rx: 5, tx: 90 },
  { name: 'nada', rx: 0, tx: 0 },
  { name: 'medio', rx: 50, tx: 40 },
];
const nombres = (v: { name: string }[]) => v.map((x) => x.name);

test('por defecto, de mayor a menor por total', () => {
  expect(ORDEN).toEqual({ campo: 'total', asc: false });
  expect(nombres(ordenar(F, ORDEN))).toEqual(['baja', 'sube', 'medio', 'nada']);
});

test('ordena por bajada o por subida, en los dos sentidos', () => {
  expect(nombres(ordenar(F, { campo: 'rx', asc: false }))).toEqual(['baja', 'medio', 'sube', 'nada']);
  expect(nombres(ordenar(F, { campo: 'tx', asc: false }))).toEqual(['sube', 'medio', 'baja', 'nada']);
  expect(nombres(ordenar(F, { campo: 'tx', asc: true }))).toEqual(['nada', 'baja', 'medio', 'sube']);
  expect(nombres(F)).toEqual(['baja', 'sube', 'nada', 'medio']); // no toca el original
});

test('un clic elige la columna de mayor a menor; otro clic en la misma la invierte', () => {
  let o = ORDEN;
  o = alternar(o, 'tx'); expect(o).toEqual({ campo: 'tx', asc: false });
  o = alternar(o, 'tx'); expect(o).toEqual({ campo: 'tx', asc: true });
  o = alternar(o, 'tx'); expect(o).toEqual({ campo: 'tx', asc: false });
  o = alternar({ campo: 'tx', asc: true }, 'rx'); expect(o).toEqual({ campo: 'rx', asc: false });
});

test('los empates no bailan: van por nombre, vengan como vengan', () => {
  const ceros = ['c', 'a', 'b'].map((name) => ({ name, rx: 0, tx: 0 }));
  for (const asc of [true, false]) {
    expect(nombres(ordenar(ceros, { campo: 'rx', asc }))).toEqual(['a', 'b', 'c']);
    expect(nombres(ordenar([...ceros].reverse(), { campo: 'rx', asc }))).toEqual(['a', 'b', 'c']);
  }
});

test('lo que no suma en el total sigue al final, en cualquier orden', () => {
  const v = [{ name: 'vpn', rx: 999, tx: 999, suma: false }, ...F];
  expect(nombres(ordenar(v, ORDEN)).at(-1)).toBe('vpn');
  expect(nombres(ordenar(v, { campo: 'rx', asc: true })).at(-1)).toBe('vpn');
});

const muestra = (apps: [string, number, number][]): Sample[] => [{
  ts: 1, deltas: apps.map(([iface, rx, tx]) => ({ iface, rx, tx })),
  apps: apps.map(([app, rx, tx]) => ({ app, rx, tx })), flows: apps.map(([host, rx, tx]) => ({ app: 'x', host, rx, tx })),
}];

test('el top 10 se elige con el orden pedido, no se reordena el de siempre', () => {
  // Once apps que bajan mucho y una que solo sube: por total queda fuera; por subida, primera.
  const v: [string, number, number][] = Array.from({ length: 11 }, (_, i) => [`baja${i}`, 1000 + i, 0]);
  v.push(['subidor', 0, 500]);
  const subida = { campo: 'tx', asc: false } as const;
  expect(topApps(muestra(v)).map((a) => a.app)).not.toContain('subidor');
  expect(topApps(muestra(v), subida)[0].app).toBe('subidor');
  expect(topHosts(muestra(v), subida)[0].host).toBe('subidor');
  expect(ifaceRows(muestra(v), ['subidor', 'baja0'], true, subida)[0].iface).toBe('subidor');
});

test('en el histórico, el porcentaje es del dato por el que se ordena', () => {
  const pct = (campo: 'rx' | 'tx' | 'total') =>
    Object.fromEntries(withPct([{ name: 'a', rx: 90, tx: 10 }, { name: 'b', rx: 10, tx: 90 }], 10, { campo, asc: false }).map((r) => [r.name, r.pct]));
  expect(pct('total')).toEqual({ a: 50, b: 50 });
  expect(pct('rx')).toEqual({ a: 90, b: 10 });
  expect(pct('tx')).toEqual({ a: 10, b: 90 });
  expect(valor({ rx: 2, tx: 3 }, 'total')).toBe(5);
});
