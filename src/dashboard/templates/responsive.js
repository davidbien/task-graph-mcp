// Shared by every dashboard page: gives each data cell its column's name, so responsive.css can show a table on a
// phone as stacked rows; and gives a Codex seat's name the link an iPhone or iPad can open. Run at load and again after
// every htmx swap ( the tables are redrawn every few seconds ).
(function () {
    function labelTables(root) {
        (root || document).querySelectorAll('table').forEach(function (table) {
            const head = table.tHead && table.tHead.rows[0];
            if (!head) return;
            // A header cell spanning n columns names each of them.
            const names = [];
            Array.from(head.cells).forEach(function (th) {
                for (let i = 0; i < (th.colSpan || 1); i++) names.push(th.textContent.trim());
            });
            table.classList.add('stackable');
            Array.from(table.tBodies).forEach(function (tbody) {
                Array.from(tbody.rows).forEach(function (tr) {
                    let col = 0;
                    Array.from(tr.cells).forEach(function (td) {
                        // A cell spanning the row ( a detail or empty-state row ) gets no name.
                        const span = td.colSpan || 1;
                        td.dataset.label = span > 1 ? '' : (names[col] || '');
                        col += span;
                    });
                });
            });
        });
    }
    // A Codex seat's `ChatGPT app` link opens its chat there. The Mac's app takes codex://threads/...; the iPhone's and the
    // iPad's take the https link which OpenAI's site declares for them. ( An iPad calls itself a Macintosh. )
    const phoneApp = /iPhone|iPad/.test(navigator.userAgent)
        || (/Macintosh/.test(navigator.userAgent) && navigator.maxTouchPoints > 1);
    function chatLinks(root) {
        if (!phoneApp) return;
        root.querySelectorAll('a[href^="codex://threads/"]').forEach(function (a) {
            const chat = /^codex:\/\/threads\/([0-9a-f-]{36})(\?|$)/i.exec(a.getAttribute('href'));
            if (chat) a.setAttribute('href', 'https://chatgpt.com/codex/open-app?codex_thread_id=' + chat[1]);
        });
    }
    // Pages redraw their tables by htmx or by their own scripts: any change to the page relabels, at once - an observer
    // is heard before the browser paints, so a redrawn table is never seen without its labels. ( Left to the next
    // animation frame, a phone showed the plain table for up to a second at each refresh, then the stacked one. )
    document.addEventListener('DOMContentLoaded', function () {
        labelTables(document);
        chatLinks(document);
        new MutationObserver(function (records) {
            if (records.some(function (r) { return r.type === 'childList'; })) {
                labelTables(document);
                chatLinks(document);
            }
        }).observe(document.body, { childList: true, subtree: true });
    });
    window.labelTables = labelTables;
})();
