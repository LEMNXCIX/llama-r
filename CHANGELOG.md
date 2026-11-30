# Changelog

## [Unreleased]

- **Cambio de comportamiento (SSE):** los fallos que ocurren una vez iniciado el stream se emiten como un frame con nombre `event: error` y datos JSON `{code, message}`, en lugar de un `data: Error: …` ordinario. El estado HTTP sigue siendo 200 porque el stream ya comenzó. Los clientes que solo usan `EventSource.onmessage` dejan de ver esos errores: deben suscribirse explícitamente al evento `error` (y distinguirlo de los errores de conexión del navegador). Los eventos normales no cambian.
- Rendimiento y recursos (Fase 10-D3): ventanas de contexto reales y aproximadas en el catálogo de capacidades (Ollama/OpenAI-compatible/OpenRouter 128k, Anthropic 200k, Gemini 1M; OpenCode y modelos desconocidos sin ventana declarada) y caché aditiva de resúmenes de compaction por `(conversation_id, budget_key, history_hash = SHA-256 de la ventana acotada de historial)`, en una tabla `compaction_summaries` separada de `summaries` (continuous learning / RAG). El valor cacheado guarda la memoria **y** el historial compactado: en un hit se repite el sufijo recortado, no el historial original. Dos turnos con la misma ventana comparten entrada (no se re-resume el prefijo); una ventana distinta falla. Las filas se podan al borrar o purgar la conversación, y una tabla anterior al hash se reconstruye en el boot descartando sus filas obsoletas.

## [0.2.0] - 2026-11-25

- Hardening de red (Fase 10-A): seguridad operativa, red y aislamiento.
- `/metrics`: endpoint de métricas en formato Prometheus.
- CI/release: pipeline de integración continua y publicación.
- Breaking change: el historial de conversaciones queda detrás del admin token (`X-Admin-Token`).
