# F-dashboard-sql-delete: read ( orc-linux-task, 2026-12-18 )

Commit 128228b by neon2-linux-task. **Pass.** The SQL route was already read-only ( SELECT / WITH, read-only connection, authorizer ): only its messages now name the rule. The real hole was elsewhere and is closed: `dashboard_delete_task` ( DELETE /tasks/{id}, bulk delete ) refuses a graded task or a parent holding one, "findings are kept; cancel instead". Deployed.
