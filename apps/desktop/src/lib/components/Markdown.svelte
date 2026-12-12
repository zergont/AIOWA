<script lang="ts">
  /**
   * Ответ модели с разметкой Markdown (окно «Агент»). Текст разбирается в дерево (`markdown.ts`),
   * дерево рисуется своими элементами: `{@html}` здесь нет, и что бы ни написала модель, в окно
   * попадут только буквы.
   */
  import { parse, type Block, type Inline } from "../markdown";

  interface Props {
    source: string;
  }
  let { source }: Props = $props();

  const blocks = $derived(parse(source));
</script>

{#snippet spans(nodes: Inline[])}
  {#each nodes as n, i (i)}
    {#if n.t === "text"}{n.s}{:else if n.t === "strong"}<strong>{@render spans(n.c)}</strong>{:else if n.t === "em"}<em>{@render spans(n.c)}</em>{:else}<code>{n.s}</code>{/if}
  {/each}
{/snippet}

{#snippet tree(list: Block[])}
  {#each list as b, i (i)}
    {#if b.t === "p"}
      <p>{@render spans(b.c)}</p>
    {:else if b.t === "h"}
      <p class="h h{b.level}">{@render spans(b.c)}</p>
    {:else if b.t === "list"}
      <svelte:element this={b.ordered ? "ol" : "ul"} start={b.ordered ? b.start : undefined}>
        {#each b.items as item, n (n)}
          <li>
            <span class="item">{@render spans(item.c)}</span>
            {#if item.children.length}{@render tree(item.children)}{/if}
          </li>
        {/each}
      </svelte:element>
    {:else if b.t === "table"}
      <div class="table-wrap">
        <table>
          <thead>
            <tr>
              {#each b.head as cell, n (n)}<th style:text-align={b.align[n] ?? undefined}>{@render spans(cell)}</th>{/each}
            </tr>
          </thead>
          <tbody>
            {#each b.rows as row, r (r)}
              <tr>
                {#each row as cell, n (n)}<td style:text-align={b.align[n] ?? undefined}>{@render spans(cell)}</td>{/each}
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {:else if b.t === "code"}
      <pre>{b.s}</pre>
    {:else if b.t === "quote"}
      <blockquote>{@render tree(b.c)}</blockquote>
    {:else}
      <hr />
    {/if}
  {/each}
{/snippet}

<div class="md">{@render tree(blocks)}</div>

<style>
  .md {
    font: var(--text-body);
    color: var(--fg-1);
    overflow-wrap: anywhere;
    user-select: text;
  }
  .md :global(p) {
    margin: 0 0 var(--space-2);
    white-space: pre-line;
  }
  .md :global(.h) {
    font: var(--text-body-strong);
    margin-top: var(--space-3);
  }
  .md :global(.h1) {
    font: 600 16px/22px var(--font-display);
  }
  .md :global(ul),
  .md :global(ol) {
    margin: 0 0 var(--space-2);
    padding-left: 22px;
  }
  .md :global(li) {
    margin: 2px 0;
  }
  .md :global(li > ul),
  .md :global(li > ol) {
    margin: 2px 0 0;
  }
  .md :global(.item) {
    white-space: pre-line;
  }
  .md :global(code) {
    font: 13px/18px var(--font-mono);
    padding: 0 3px;
    border-radius: 3px;
    background: var(--bg-selected);
  }
  .md :global(pre) {
    margin: 0 0 var(--space-2);
    padding: var(--space-2) var(--space-3);
    border-radius: var(--radius-control);
    background: var(--bg-selected);
    font: 13px/18px var(--font-mono);
    white-space: pre-wrap;
  }
  .md :global(blockquote) {
    margin: 0 0 var(--space-2);
    padding-left: var(--space-3);
    border-left: 2px solid var(--stroke-2);
    color: var(--fg-2);
  }
  .md :global(hr) {
    border: 0;
    border-top: 1px solid var(--stroke-1);
    margin: var(--space-3) 0;
  }
  .table-wrap {
    overflow-x: auto;
    margin: 0 0 var(--space-2);
  }
  table {
    border-collapse: collapse;
    font: var(--text-body);
  }
  th,
  td {
    padding: 4px 10px;
    border: 1px solid var(--stroke-1);
    vertical-align: top;
    text-align: left;
  }
  th {
    font-weight: 600;
    background: var(--bg-layer);
  }
  .md > :global(:last-child) {
    margin-bottom: 0;
  }
</style>
