<script setup lang="ts">
import { computed } from 'vue'
import { formatBytes } from '../format'

const props = defineProps({
  label: { type: String, default: 'Volume' },
  used: { type: Number, default: 0 },
  capacity: { type: Number, default: 0 },
  title: { type: String, default: '' },
})

const usedBytes = computed(() => Math.max(0, Number(props.used) || 0))
const capacityBytes = computed(() => Math.max(0, Number(props.capacity) || 0))
const percent = computed(() => {
  if (capacityBytes.value <= 0) return 0
  return (usedBytes.value / capacityBytes.value) * 100
})
const barWidth = computed(() => Math.min(100, Math.max(0, percent.value)))
const isPool = computed(() => props.label.trim().toLowerCase() === 'pool')
const summary = computed(
  () => `${props.label}: ${formatBytes(usedBytes.value)} used of ${formatBytes(capacityBytes.value)} (${percent.value.toFixed(1)}%)`,
)
</script>

<template>
  <div
    class="storage-meter"
    :class="{ pool: isPool, empty: capacityBytes <= 0 }"
    :title="title || summary"
    role="img"
    :aria-label="summary"
  >
    <span class="storage-meter-label">{{ label }}</span>
    <div class="progress storage-meter-bar">
      <div :style="{ width: barWidth + '%' }"></div>
    </div>
    <span class="storage-meter-value">
      {{ formatBytes(usedBytes) }} of {{ formatBytes(capacityBytes) }}
    </span>
    <span class="storage-meter-percent">{{ percent.toFixed(1) }}%</span>
  </div>
</template>
