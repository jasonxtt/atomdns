<script setup>
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import ListEditor from '../../components/rules/ListEditor.vue'
import { getJSON } from '../../api/http'
import { operationReason, supportsOperation } from '../../api/runtimeCapabilities'

// One editor per manageable `hosts` tag. A tag is manageable only when it reads
// one dedicated .txt file; the runtime decides and explains the rest.
const hosts = ref([])
const loading = ref(true)
const error = ref('')

const canRead = computed(() => supportsOperation('rules.local.read'))
const manageable = computed(() => hosts.value.filter((item) => item.manageable))
const blocked = computed(() => hosts.value.filter((item) => !item.manageable))

async function load() {
  if (!canRead.value) {
    loading.value = false
    return
  }
  try {
    const payload = await getJSON('/api/v1/rules/hosts')
    hosts.value = Array.isArray(payload?.hosts) ? payload.hosts : []
    error.value = ''
  } catch (failure) {
    if (failure.status === 404) error.value = '当前运行时不支持在线编辑 hosts 规则'
    else error.value = `读取失败: ${failure.message}`
  } finally {
    loading.value = false
  }
}

// A configuration save adds or removes tags; the list is read again, while the
// editors of unchanged tags keep their own unpublished text.
onMounted(() => {
  load()
  window.addEventListener('atomdns-log-refresh', load)
})
onBeforeUnmount(() => window.removeEventListener('atomdns-log-refresh', load))

function tagTitle(tag) {
  return `hosts · ${tag}`
}
</script>

<template>
  <div class="rt-settings-page">
    <div v-if="!canRead" class="panel">
      <p>{{ operationReason('rules.local.read') }}</p>
    </div>
    <div v-else-if="loading" class="panel">
      <p>正在读取 hosts 规则…</p>
    </div>
    <div v-else-if="error" class="panel">
      <p>{{ error }}</p>
    </div>
    <template v-else>
      <ListEditor
        v-for="item in manageable"
        :key="item.tag"
        :tag="item.tag"
        :title="tagTitle(item.tag)"
        hint="每行“域名 地址”，例如 example.com 192.0.2.1；可写多个 IPv4/IPv6 地址，行内 # 之后是注释。保存后立即生效，已缓存的域名按 TTL 到期后更新。"
      />
      <div v-if="blocked.length" class="panel">
        <p><strong>以下 hosts 规则不能在页面编辑</strong></p>
        <p v-for="item in blocked" :key="item.tag">{{ item.tag }}：{{ item.reason }}</p>
        <p>要在线编辑，请在配置里把该 hosts 改为只读取一个独立的 .txt 文件，并且不要写 inline entries。</p>
      </div>
      <div v-if="!manageable.length && !blocked.length" class="panel">
        <p>当前配置没有 hosts 插件。添加一个只读取单个 .txt 文件的 hosts 规则后，这里会出现它的编辑器。</p>
      </div>
    </template>
  </div>
</template>
