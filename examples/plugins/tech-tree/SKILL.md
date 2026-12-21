---
name: tech-tree
description: Read, update, and light up feature roadmap DAG nodes in Anix PeerStore namespace `tech_tree`
---

# Anix Tech Tree Plugin (`tech_tree` PeerStore Namespace)

You are collaborating on the user's **local-first Tech Tree**, stored in Anix's Peer-Equal LWW store under namespace `tech_tree` (automatically synced across online Hive peers when enabled; no master node, no Git sync).

## Record Schema
- Project metadata key: `proj/<project_id>` -> `{ kind: "project", id, name, subtitle, groups: [{ id, name, accent, order }] }`
- Feature node key: `node/<project_id>/<node_id>` -> `{ kind: "node", project_id, id, group, order, title, status: "done" | "in_progress" | "planned", dot, description, refs: [path...], tasks: [{ label, done }], deps: [{ id, style: "solid" | "dashed" }], count, session_id?, updated_at_ms }`

## How to Inspect & Update Nodes (Prefer Plugin CLI, Fallback to `anix-agent store`)
1. **Light up a completed feature** (marks `status = "done"` and checks off all tasks):
   `anix-agent plugin run tech-tree light <project_id> <node_id> --note "<brief completion note>"`
2. **Create or update a feature node** (partial update preserves existing fields):
   `anix-agent plugin run tech-tree set <project_id> <node_id> --group <g> --title "<title>" --status in_progress --task "Task 1:1" --task "Task 2:0" --dep <dep_id[:dashed]> --ref <path>`
3. **List current nodes**:
   `anix-agent plugin run tech-tree list --project <project_id>`
4. **Zero-dependency fallback** (works on any OS/container even without Python):
   `anix-agent store get tech_tree node/<project_id>/<node_id>`
   `anix-agent store put tech_tree node/<project_id>/<node_id> --value '<updated-json>'`

## Workflow Convention
- When the user mentions `@tree:<project>/<node>`, inspect the attached `<anix-ref>` tasks and `refs` before coding.
- After completing the requested tasks and passing verification, update the node's `tasks` or run `light` so the Tech Tree DAG lights up immediately across all synced machines.
