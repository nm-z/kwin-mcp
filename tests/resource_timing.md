# Resource timing check

Serve a local page with a stylesheet and a data URI favicon. Give both
HTTP URLs query strings and use distinctive text in the two responses.
Run the production server over stdio and start an isolated desktop. Use
a fresh Chrome data directory and keep the viewer closed.

1. Call `network_start` with `reload=true`. After the page finishes,
   stop into a new directory. The first entry should be the navigation,
   the second the stylesheet. Compare their statuses and decoded sizes
   with the local server. Both output files should have mode 0600.
2. Start without a reload on an idle page. Stop into the first directory.
   The call should fail and both file hashes should stay unchanged. Stop
   into a new directory. With no new resources the HAR has zero entries
   and the NDJSON is empty.
3. Load a page with 163 separate stylesheets. Repeat step 1. Check for
   164 entries including the document across the export batch boundary.
   Neither the query strings nor the response text should occur in either file.
4. Start an interval, close the browser, launch it again and repeat step 1.
   The old interval should no longer block the new one. Stop the desktop.
