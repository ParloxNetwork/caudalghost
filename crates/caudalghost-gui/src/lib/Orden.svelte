<script lang="ts">
  import { alternar, type Campo, type Orden } from '#lib/orden.ts';
  let { orden = $bindable(), de }: { orden: Orden; de: string } = $props();
  const CAMPOS: { campo: Campo; signo: string; nombre: string }[] = [
    { campo: 'rx', signo: '↓', nombre: 'bajada' },
    { campo: 'tx', signo: '↑', nombre: 'subida' },
    { campo: 'total', signo: 'Σ', nombre: 'total' },
  ];
  const ayuda = (c: Campo, nombre: string) => orden.campo === c
    ? `Por ${nombre}, de ${orden.asc ? 'menor a mayor' : 'mayor a menor'}. Clic para invertir`
    : `Ordenar por ${nombre}`;
</script>

<div class="ord" role="group" aria-label="Orden de {de}">
  {#each CAMPOS as c (c.campo)}
    <button class:on={orden.campo === c.campo} aria-pressed={orden.campo === c.campo}
      aria-label={ayuda(c.campo, c.nombre)} title={ayuda(c.campo, c.nombre)}
      onclick={() => (orden = alternar(orden, c.campo))}>{c.signo}<i class:asc={orden.asc}></i></button>
  {/each}
</div>

<style>
  .ord { display: flex; margin: -4px -4px -4px 0; }
  button {
    display: flex; align-items: center; justify-content: center; gap: 3px; width: 26px; height: 20px; padding: 0;
    background: none; border: 0; border-radius: 5px; cursor: pointer;
    font-family: var(--cg-font-mono); font-size: 11px; line-height: 1; color: var(--cg-text-tertiary);
    transition: color 120ms ease-out;
  }
  button.on { color: var(--cg-text); }
  button:focus-visible { outline: 1px solid var(--cg-accent); outline-offset: -1px; }
  @media (hover: hover) { button:hover { color: var(--cg-text-secondary); } button.on:hover { color: var(--cg-text); } }
  /* El triángulo siempre ocupa su sitio: elegir otra columna no mueve nada. */
  i { width: 0; height: 0; border: 3px solid transparent; border-bottom-width: 0; border-top: 4px solid transparent; }
  .on i { border-top-color: currentColor; transition: transform 140ms cubic-bezier(0.23, 1, 0.32, 1); }
  .on i.asc { transform: rotate(180deg); }
  @media (prefers-reduced-motion: reduce) { button, .on i { transition: none; } }
</style>
