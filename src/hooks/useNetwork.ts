import { useCallback, useEffect, useRef, useState } from 'react';
import { getNetworkStatus, errorText } from '../api/network';
import type { NetworkStatus } from '../types/network';
export function useNetwork() {
  const [status, setStatus] = useState<NetworkStatus | null>(null);
  const [error, setError] = useState('');
  const mounted = useRef(true);
  const fetching = useRef(false);
  const samples = useRef(new Map<string, Array<{ bytes: number; time: number; active: boolean }>>());
  const refresh = useCallback(async () => {
    if (fetching.current) return;
    fetching.current = true;
    try {
      const data = await getNetworkStatus();
      const now = performance.now();
      const next = new Map<string, Array<{ bytes: number; time: number; active: boolean }>>();
      for (const task of data.tasks) {
        const active = task.status === 'transferring';
        const previous = samples.current.get(task.id) ?? [];
        const last = previous[previous.length - 1];
        const history = active && last?.active && task.completed_bytes >= last.bytes
          ? previous.filter(sample => now - sample.time <= 4000)
          : [];
        const current = { bytes: task.completed_bytes, time: now, active };
        if (active) history.push(current);
        const base = history.find(sample => now - sample.time >= 2500)
          ?? history.find(sample => now - sample.time >= 1000);
        task.bytes_per_second = active && base && now > base.time
          ? Math.max(0, task.completed_bytes - base.bytes) * 1000 / (now - base.time) : 0;
        next.set(task.id, active ? history : [current]);
      }
      samples.current = next;
      if (mounted.current) { setStatus(data); setError(''); }
    }
    catch (err) {
      if (mounted.current) {
        setError(errorText(err));
        setStatus(previous => previous ? {
          ...previous,
          tasks: previous.tasks.map(task => ({ ...task, bytes_per_second: 0 })),
        } : previous);
      }
    }
    finally { fetching.current = false; }
  }, []);
  useEffect(() => { mounted.current = true; void refresh(); const timer = window.setInterval(refresh, 1000); return () => { mounted.current = false; window.clearInterval(timer); }; }, [refresh]);
  return { status, error, refresh };
}
