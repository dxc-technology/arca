import { api } from '../api.js?v=settings-source-1';
import { formatBytes, formatUptime, ringColors, icons } from '../app.js';

// ==================== DASHBOARD VIEW ====================

// Health + topology poll: two small GETs, so it runs far more often than the
// full refresh and keeps the topology card live while a node fails or rejoins.
const TOPOLOGY_POLL_MS = 3000;
// Per-request budget. A request the load balancer routes to a node that has
// just died can hang until the LB evicts that node: abort it and let the next
// poll (which round-robins to another node) answer instead.
const TOPOLOGY_TIMEOUT_MS = 2500;
// Consecutive failed polls before the last known state is flagged as stale and
// the health indicator turns to "Unreachable". Below this a failed poll is
// absorbed silently: the card keeps the last answer, so nothing flickers.
const TOPOLOGY_MAX_FAILURES = 3;

export function dashboardView() {
  return {
    health: 'unknown',
    info: {},
    stats: {},
    cluster: { enabled: false, nodes: [] },
    // False until the first /admin/cluster answer: the topology widgets render
    // a neutral loading state, never values made up from an empty object.
    clusterLoaded: false,
    topologyFailures: 0,
    topologyInFlight: false,
    bucketSizes: [],
    ringSegments: [],
    ringColors,
    icons,
    refreshInterval: null,
    topologyInterval: null,

    async load() {
      // Started first: the full refresh can take a while (it lists every
      // bucket), and the topology must not wait for it.
      this.topologyInterval = setInterval(() => this.refreshTopology(), TOPOLOGY_POLL_MS);
      await this.refresh();
      this.refreshInterval = setInterval(() => this.refresh(), 30000);
    },

    async refresh() {
      await this.refreshTopology();
      try { this.info = await api.adminGet('/info'); } catch {}
      try { this.stats = await api.adminGet('/stats'); } catch {}

      // Get per-bucket sizes via ListBuckets + ListObjects
      try {
        const buckets = await api.s3ListBuckets();
        const sizes = [];
        for (const b of buckets) {
          try {
            // Get all objects to sum sizes
            let totalSize = 0;
            let token = '';
            do {
              const params = { 'list-type': '2' };
              if (token) params['continuation-token'] = token;
              const resp = await api.request('GET', '/' + encodeURIComponent(b.name), { queryParams: params });
              const xml = await resp.text();
              const result = api.parseListObjects(xml);
              for (const obj of result.objects) totalSize += obj.size;
              token = result.isTruncated ? result.nextToken : '';
            } while (token);
            sizes.push({ name: b.name, size: totalSize, encrypted: false, versioned: false, locked: false, compressed: false });
          } catch { sizes.push({ name: b.name, size: 0, encrypted: false, versioned: false, locked: false, compressed: false }); }
        }
        // Load encryption, versioning, object-lock and compression status in parallel.
        await Promise.all(sizes.map(async (s) => {
          const [enc, vResp, lockResp, comp] = await Promise.all([
            api.s3GetBucketEncryption(s.name),
            api.s3GetBucketVersioning(s.name).catch(() => null),
            api.s3GetObjectLockConfiguration(s.name).catch(() => null),
            api.s3GetBucketCompression(s.name).catch(() => null),
          ]);
          s.encrypted = !!(enc && enc.algorithm);
          if (vResp && vResp.ok) {
            const xml = await vResp.text();
            const m = xml.match(/<Status>(.*?)<\/Status>/);
            s.versioned = m ? m[1] : false;
          }
          s.locked = !!(lockResp && lockResp.ok);
          s.compressed = comp ? (comp.algorithm || 'auto') : false;
        }));
        this.bucketSizes = sizes;
        this.computeRing(sizes);
      } catch {}
    },

    /// One health + topology probe. Skipped while the previous one is still in
    /// flight or the tab is hidden. On failure the last known state stays on
    /// screen; only TOPOLOGY_MAX_FAILURES consecutive failures mark it stale.
    async refreshTopology() {
      if (this.topologyInFlight || document.hidden) return;
      this.topologyInFlight = true;
      try {
        const endpoint = sessionStorage.getItem('arca_endpoint');
        const [hBody, cluster] = await Promise.all([
          fetch(endpoint + '/admin/health', { signal: AbortSignal.timeout(TOPOLOGY_TIMEOUT_MS) }).then(r => r.json()),
          api.adminGet('/cluster', { signal: AbortSignal.timeout(TOPOLOGY_TIMEOUT_MS) }),
        ]);
        this.health = hBody.status || 'error';
        this.cluster = this.normalizeCluster(cluster);
        this.clusterLoaded = true;
        this.topologyFailures = 0;
      } catch {
        this.topologyFailures++;
        if (this.topologyFailing()) this.health = 'error';
      } finally {
        this.topologyInFlight = false;
      }
    },

    /// Cluster members: the configured size (quorum mode), or the rows known
    /// to this node when larger (available mode has no configured size).
    nodeTotal() {
      return Math.max(this.cluster.cluster_size || 0, (this.cluster.nodes || []).length);
    },

    /// The last TOPOLOGY_MAX_FAILURES polls all failed.
    topologyFailing() {
      return this.topologyFailures >= TOPOLOGY_MAX_FAILURES;
    },

    /// Normalize a single-node deployment into the same shape the topology box
    /// renders, so the dashboard layout is identical whether or not clustering
    /// is enabled (the box then shows just this one node). `enabled` stays
    /// false, so the disk getters keep their single-node (non cluster-min) path.
    /// A cluster's nodes are sorted by endpoint: the server lists itself first,
    /// and behind a load balancer every poll is answered by a different node,
    /// so the server's order would shuffle the rows on each poll. Members that
    /// have not answered since the serving node started are known only by
    /// their endpoint (`unreached_endpoints`): they get an offline row too.
    normalizeCluster(c) {
      if (c.enabled) {
        const unreached = (c.unreached_endpoints || []).map(endpoint => ({
          node_id: null, endpoint, alive: false, local: false, config_ok: true, last_seen: null, unreached: true,
        }));
        const key = (n) => n.endpoint || n.node_id;
        const nodes = [...(c.nodes || []), ...unreached].sort((a, b) => key(a).localeCompare(key(b)));
        return { ...c, nodes };
      }
      let host;
      // In proxy mode the endpoint is the console's own origin; the node is
      // the internal upstream the requests are signed for.
      const nodeUrl = sessionStorage.getItem('arca_sign_endpoint') || sessionStorage.getItem('arca_endpoint');
      try { host = new URL(nodeUrl || window.location.origin).host; }
      catch { host = window.location.host; }
      return {
        ...c,
        node_count: 1,
        live_node_count: 1,
        has_write_quorum: true,
        nodes: [{ node_id: host || 'local node', endpoint: null, alive: true, local: true, config_ok: true, last_seen: null }],
      };
    },

    computeRing(sizes) {
      const total = sizes.reduce((s, b) => s + b.size, 0);
      if (total === 0) { this.ringSegments = []; return; }

      const circumference = 2 * Math.PI * 70; // r=70
      let offset = 0;
      this.ringSegments = sizes.filter(b => b.size > 0).map((b, i) => {
        const fraction = b.size / total;
        const dash = fraction * circumference;
        const gap = circumference - dash;
        const seg = {
          color: this.ringColors[i % this.ringColors.length],
          dash: `${dash} ${gap}`,
          offset: -offset,
        };
        offset += dash;
        return seg;
      });
    },

    renderRing() {
      let circles = '';
      if (this.ringSegments.length === 0) {
        circles = '<circle cx="100" cy="100" r="70" fill="none" stroke="#334155" stroke-width="24" opacity="0.3"/>';
      } else {
        for (const seg of this.ringSegments) {
          circles += `<circle cx="100" cy="100" r="70" fill="none" stroke="${seg.color}" stroke-width="24" stroke-dasharray="${seg.dash}" stroke-dashoffset="${seg.offset}" transform="rotate(-90 100 100)" class="ring-segment" stroke-linecap="round"/>`;
        }
      }
      const totalLabel = formatBytes(this.stats.total_size_bytes || 0);
      return `<svg viewBox="0 0 200 200" class="w-48 h-48">${circles}<text x="100" y="95" text-anchor="middle" fill="#e2e8f0" font-size="16" font-weight="600" font-family="DM Sans, system-ui">${totalLabel}</text><text x="100" y="115" text-anchor="middle" fill="#94a3b8" font-size="10" font-family="DM Sans, system-ui">Total</text></svg>`;
    },

    /// Effective disk total: the cluster-wide minimum (smallest node bounds a
    /// full-replication cluster) when clustered, else this node's disk.
    diskTotal() {
      return (this.cluster.enabled && this.cluster.disk_total_bytes != null)
        ? this.cluster.disk_total_bytes : this.stats.disk_total_bytes;
    },
    /// Effective free space: the cluster-wide minimum when clustered.
    diskAvailable() {
      return (this.cluster.enabled && this.cluster.disk_available_bytes != null)
        ? this.cluster.disk_available_bytes : this.stats.disk_available_bytes;
    },

    /// How the browser reaches Arca: 'http' when the browser's endpoint is
    /// plain HTTP, 'tls' when it is https:// and Arca terminates TLS itself,
    /// 'proxy' when it is https:// but Arca listens on plain HTTP (TLS
    /// terminated by a reverse proxy, or by the console in proxy mode).
    transport() {
      const endpoint = sessionStorage.getItem('arca_endpoint') || '';
      if (!endpoint.toLowerCase().startsWith('https://')) return 'http';
      return this.info.tls_enabled ? 'tls' : 'proxy';
    },

    /// Compact "Ns/Nm/Nh/Nd ago" for a node's last health contact.
    relativeTime(iso) {
      if (!iso) return '—';
      const then = new Date(iso).getTime();
      if (isNaN(then)) return '—';
      const s = Math.max(0, Math.floor((Date.now() - then) / 1000));
      if (s < 60) return s + 's ago';
      const m = Math.floor(s / 60);
      if (m < 60) return m + 'm ago';
      const h = Math.floor(m / 60);
      if (h < 24) return h + 'h ago';
      return Math.floor(h / 24) + 'd ago';
    },

    formatBytes,
    formatUptime,

    destroy() {
      clearInterval(this.refreshInterval);
      clearInterval(this.topologyInterval);
    },
  };
}
