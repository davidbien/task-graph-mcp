// Shared by every dashboard page: gives each data cell its column's name, so responsive.css can show a table on a
// phone as stacked rows. Run at load and again after every htmx swap ( the tables are redrawn every few seconds ).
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
    // Pages redraw their tables by htmx or by their own scripts: any change to the page relabels, at once - an observer
    // is heard before the browser paints, so a redrawn table is never seen without its labels. ( Left to the next
    // animation frame, a phone showed the plain table for up to a second at each refresh, then the stacked one. )
    document.addEventListener('DOMContentLoaded', function () {
        labelTables(document);
        new MutationObserver(function (records) {
            if (records.some(function (r) { return r.type === 'childList'; })) labelTables(document);
        }).observe(document.body, { childList: true, subtree: true });
    });
    window.labelTables = labelTables;
})();
