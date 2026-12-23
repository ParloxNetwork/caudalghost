import { ORDEN } from './orden';

/** Orden elegido en cada tarjeta. Dura mientras la ventana está abierta, también al cambiar de vista. */
export const orden = $state({
  apps: ORDEN, ifaces: ORDEN, hosts: ORDEN,
  histApps: ORDEN, histIfaces: ORDEN, histHosts: ORDEN,
});
