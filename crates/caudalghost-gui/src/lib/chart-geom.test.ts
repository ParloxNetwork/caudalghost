import { expect, test } from 'vitest';
import { clampTooltip, yRange } from './chart-geom';

test('primer punto (left≈0): el centro se recorta a medio ancho', () => {
  const r = clampTooltip(0, 100, 120, 30, 600);
  expect(r.left).toBe(60); // no deja que el borde izquierdo salga
  expect(r.flipY).toBe(false);
});

test('último punto (left≈plotW): el centro se recorta a plotW - medio ancho', () => {
  const r = clampTooltip(600, 100, 120, 30, 600);
  expect(r.left).toBe(540);
});

test('punto en zona central: sin recorte', () => {
  const r = clampTooltip(300, 100, 120, 30, 600);
  expect(r.left).toBe(300);
});

test('punto muy arriba: flip a debajo', () => {
  const r = clampTooltip(300, 5, 120, 30, 600); // 5 - 30 - 8 < 0
  expect(r.flipY).toBe(true);
});

test('el eje de caudal parte siempre de cero, con aire arriba', () => {
  // Con relleno, un eje que empieza en el mínimo exagera las diferencias.
  expect(yRange(5_000_000)).toEqual([0, 5_500_000]);
  expect(yRange(0)).toEqual([0, 100]); // sin tráfico: una línea en la base, no un eje vacío
  expect(yRange(null)).toEqual([0, 100]); // aún sin datos
});
