<!-- A progress bar. Without `value` it shows that something is happening, with no estimate. -->
<script lang="ts">
  let { value = null, label }: { value?: number | null; label: string } = $props();
</script>

<div
  class="track"
  role="progressbar"
  aria-label={label}
  aria-valuemin={0}
  aria-valuemax={100}
  aria-valuenow={value === null ? undefined : Math.round(value * 100)}
>
  <div
    class={["fill", { indeterminate: value === null }]}
    style:width={value === null ? undefined : `${Math.min(1, Math.max(0, value)) * 100}%`}
  ></div>
</div>

<style>
  .track {
    height: 6px;
    border-radius: 3px;
    background: var(--track);
    overflow: hidden;
  }
  .fill {
    height: 100%;
    background: var(--accent);
    transition: width 0.3s;
  }
  .indeterminate {
    width: 30%;
    animation: slide 1.4s ease-in-out infinite;
  }
  @keyframes slide {
    from {
      transform: translateX(-100%);
    }
    to {
      transform: translateX(340%);
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .indeterminate {
      animation: none;
      width: 100%;
      opacity: 0.4;
    }
  }
</style>
