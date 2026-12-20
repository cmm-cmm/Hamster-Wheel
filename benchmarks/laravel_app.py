#!/usr/bin/env python3
"""Adds three application pages to a Laravel app: a database read, a file session
and a file upload.

  benchmarks/laravel_app.py --laravel PATH

benchmarks/frankenphp_linux.py runs it itself for its app group.

What it changes in the application, all idempotent:

* `bench_items` in the app's SQLite database (`database/database.sqlite`),
  10,000 deterministic rows (id, sku, name, category, price, stock), filled
  when it is missing or holds another count.
* Three routes in `routes/web.php`, between marker comments, inside the `web`
  middleware group like any page of the application:
  - `GET /bench/db` reads 20 rows by primary key with the query builder and
    returns them as JSON.
  - `GET /bench/session` reads and writes a session through Laravel's file
    session handler: a visit counter and a small cart. The session belongs to
    the client connection (its source port), so each keep-alive connection is
    one returning visitor whose requests run one after another, as a browser's
    do. The id also carries the SAPI, so servers whose PHP runs as different
    users never share a session file.
  - `POST /bench/upload` takes a multipart file field `file`, hashes it with
    SHA-256 and returns the size and hash. CSRF checking is off for this route
    only, as for an API endpoint.
* `storage/framework/bench-sessions/`, emptied, writable by every user (Apache
  runs PHP as www-data).

`upload_body(directory)` writes the multipart request body the upload cell
sends and returns its path and Content-Type.
"""

import argparse
import os
import random
import shutil
import sqlite3

ITEMS = 10_000
UPLOAD_BYTES = 256 * 1024
BOUNDARY = "hamster-bench-boundary-7d3f"
BEGIN = "// hamster-bench-app: begin"
END = "// hamster-bench-app: end"
ROUTES = f"""{BEGIN}
Route::get('/bench/db', function () {{
    $ids = [];
    for ($i = 0; $i < 20; $i++) {{
        $ids[] = mt_rand(1, {ITEMS});
    }}
    $items = \\Illuminate\\Support\\Facades\\DB::table('bench_items')
        ->whereIn('id', $ids)->orderBy('id')->get(['id', 'sku', 'name', 'category', 'price', 'stock']);
    return response()->json(['count' => $items->count(), 'items' => $items]);
}});
Route::get('/bench/session', function (\\Illuminate\\Http\\Request $request) {{
    $id = sha1(PHP_SAPI . '|' . $request->server('REMOTE_PORT'));
    $handler = new \\Illuminate\\Session\\FileSessionHandler(
        app('files'), storage_path('framework/bench-sessions'), 120);
    $session = new \\Illuminate\\Session\\Store('bench_session', $handler, $id);
    $session->start();
    $visits = $session->get('visits', 0) + 1;
    $session->put('visits', $visits);
    $cart = $session->get('cart', []);
    $cart[] = ['sku' => 'SKU-' . ($visits % 50), 'quantity' => 1 + $visits % 3];
    $session->put('cart', array_slice($cart, -10));
    $session->save();
    return response()->json(['visits' => $visits, 'cart' => count($session->get('cart'))]);
}});
Route::post('/bench/upload', function (\\Illuminate\\Http\\Request $request) {{
    $file = $request->file('file');
    abort_unless($file !== null && $file->isValid(), 422);
    return response()->json(['size' => $file->getSize(),
                             'sha256' => hash_file('sha256', $file->getRealPath())]);
}})->withoutMiddleware([
    \\Illuminate\\Foundation\\Http\\Middleware\\ValidateCsrfToken::class,
    \\Illuminate\\Foundation\\Http\\Middleware\\VerifyCsrfToken::class,
]);
{END}
"""
CATEGORIES = ["books", "music", "garden", "kitchen", "toys", "sports", "office", "tools"]


def fill(database, rows=ITEMS):
    connection = sqlite3.connect(database)
    try:
        have = None
        try:
            have = connection.execute("SELECT COUNT(*) FROM bench_items").fetchone()[0]
        except sqlite3.OperationalError:
            pass
        if have == rows:
            return False
        connection.execute("DROP TABLE IF EXISTS bench_items")
        connection.execute("CREATE TABLE bench_items (id INTEGER PRIMARY KEY, sku TEXT NOT NULL, "
                           "name TEXT NOT NULL, category TEXT NOT NULL, price INTEGER NOT NULL, "
                           "stock INTEGER NOT NULL)")
        generator = random.Random(20261220)
        connection.executemany(
            "INSERT INTO bench_items VALUES (?, ?, ?, ?, ?, ?)",
            ((index, f"SKU-{index:06d}", f"Item {index} {generator.choice(CATEGORIES)}",
              generator.choice(CATEGORIES), generator.randrange(100, 1_000_000),
              generator.randrange(0, 500)) for index in range(1, rows + 1)))
        connection.commit()
        return True
    finally:
        connection.close()


def install_routes(laravel):
    path = os.path.join(laravel, "routes", "web.php")
    with open(path, encoding="utf-8") as handle:
        text = handle.read()
    if BEGIN in text:
        start = text.index(BEGIN)
        end = text.index(END) + len(END) + 1
        text = text[:start] + text[end:]
    text = text.rstrip("\n") + "\n\n" + ROUTES
    with open(path, "w", encoding="utf-8") as handle:
        handle.write(text)


def reset_sessions(laravel):
    directory = os.path.join(laravel, "storage", "framework", "bench-sessions")
    shutil.rmtree(directory, ignore_errors=True)
    os.makedirs(directory)
    os.chmod(directory, 0o777)


def install(laravel):
    database = os.path.join(laravel, "database", "database.sqlite")
    fill(database)
    # Apache's children run as www-data and open the database read-only;
    # SQLite still needs to read the file and its directory.
    for path in (database, os.path.dirname(database)):
        os.chmod(path, os.stat(path).st_mode | 0o044 | (0o011 if os.path.isdir(path) else 0))
    install_routes(laravel)
    reset_sessions(laravel)


def upload_body(directory):
    """The upload cell's request body: one 256 KiB file field."""
    data = random.Random(7).randbytes(UPLOAD_BYTES)
    body = (f"--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; "
            f"filename=\"photo.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n").encode()
    body += data + f"\r\n--{BOUNDARY}--\r\n".encode()
    path = os.path.join(directory, "upload.body")
    with open(path, "wb") as handle:
        handle.write(body)
    return path, f"multipart/form-data; boundary={BOUNDARY}"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--laravel", required=True)
    args = parser.parse_args()
    install(os.path.abspath(args.laravel))


if __name__ == "__main__":
    main()
