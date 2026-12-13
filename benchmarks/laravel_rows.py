#!/usr/bin/env python3
"""Adds a page that lists one table of N rows, unpaginated, to a Laravel app.

  benchmarks/laravel_rows.py --laravel PATH [--rows 1000000]

benchmarks/frankenphp_linux.py runs it itself for its rows group.

What it changes in the application, all idempotent:

* `bench_rows` in the app's SQLite database (`database/database.sqlite`),
  filled with N deterministic rows (id, name, email, city, amount, created_at)
  when it is missing or holds another count.
* `resources/views/bench-rows.blade.php`, an HTML table of every row.
* A `GET /rows` route in `routes/web.php`, between marker comments, that reads
  the table with the query builder's `cursor()` (one row in PHP memory at a
  time; the rendered page is still built in memory by Blade) and renders the
  view.

The page is the same for every server measured against it, so it measures
how each one carries a large response, with Laravel's own work held equal.
"""

import argparse
import os
import random
import sqlite3

DEFAULT_ROWS = 1_000_000
BEGIN = "// hamster-bench-rows: begin"
END = "// hamster-bench-rows: end"
ROUTE = f"""{BEGIN}
Route::get('/rows', function () {{
    return view('bench-rows', [
        'rows' => \\Illuminate\\Support\\Facades\\DB::table('bench_rows')->orderBy('id')->cursor(),
    ]);
}});
{END}
"""
VIEW = """<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>All rows</title></head>
<body>
<table>
<thead><tr><th>#</th><th>Name</th><th>Email</th><th>City</th><th>Amount</th><th>Created</th></tr></thead>
<tbody>
@foreach ($rows as $row)
<tr><td>{{ $row->id }}</td><td>{{ $row->name }}</td><td>{{ $row->email }}</td><td>{{ $row->city }}</td><td>{{ number_format($row->amount / 100, 2) }}</td><td>{{ $row->created_at }}</td></tr>
@endforeach
</tbody>
</table>
</body>
</html>
"""
FIRST = ["An", "Binh", "Chi", "Dung", "Giang", "Hai", "Khanh", "Lan", "Minh", "Nam", "Phuong",
         "Quang", "Son", "Thao", "Trang", "Tuan", "Vy", "Yen"]
LAST = ["Nguyen", "Tran", "Le", "Pham", "Hoang", "Vu", "Dang", "Bui", "Do", "Ngo"]
CITIES = ["Ha Noi", "Ho Chi Minh", "Da Nang", "Hai Phong", "Can Tho", "Hue", "Nha Trang",
          "Vung Tau", "Quy Nhon", "Da Lat"]


def fill(database, rows):
    connection = sqlite3.connect(database)
    try:
        have = None
        try:
            have = connection.execute("SELECT COUNT(*) FROM bench_rows").fetchone()[0]
        except sqlite3.OperationalError:
            pass
        if have == rows:
            return False
        connection.execute("DROP TABLE IF EXISTS bench_rows")
        connection.execute("CREATE TABLE bench_rows (id INTEGER PRIMARY KEY, name TEXT NOT NULL, "
                           "email TEXT NOT NULL, city TEXT NOT NULL, amount INTEGER NOT NULL, "
                           "created_at TEXT NOT NULL)")
        generator = random.Random(20261213)

        def row(index):
            first, last = generator.choice(FIRST), generator.choice(LAST)
            return (index, f"{last} {first}", f"{first.lower()}.{last.lower()}{index}@example.com",
                    generator.choice(CITIES), generator.randrange(1000, 10_000_000),
                    f"2026-{generator.randrange(1, 13):02d}-{generator.randrange(1, 29):02d} "
                    f"{generator.randrange(24):02d}:{generator.randrange(60):02d}:00")

        batch = 50_000
        for start in range(1, rows + 1, batch):
            connection.executemany("INSERT INTO bench_rows VALUES (?, ?, ?, ?, ?, ?)",
                                   (row(index) for index in range(start, min(start + batch, rows + 1))))
        connection.commit()
        return True
    finally:
        connection.close()


def install_route(routes):
    with open(routes, encoding="utf-8") as handle:
        text = handle.read()
    if BEGIN in text:
        head, rest = text.split(BEGIN, 1)
        _, tail = rest.split(END, 1)
        text = head + ROUTE.rstrip("\n") + tail
    else:
        text = text.rstrip("\n") + "\n\n" + ROUTE
    with open(routes, "w", encoding="utf-8") as handle:
        handle.write(text)


def install(laravel, rows):
    """Makes the table, the view and the route; returns whether rows were written."""
    laravel = os.path.abspath(laravel)
    filled = fill(os.path.join(laravel, "database", "database.sqlite"), rows)
    with open(os.path.join(laravel, "resources", "views", "bench-rows.blade.php"), "w",
              encoding="utf-8") as handle:
        handle.write(VIEW)
    install_route(os.path.join(laravel, "routes", "web.php"))
    return filled


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--laravel", required=True)
    parser.add_argument("--rows", type=int, default=DEFAULT_ROWS)
    args = parser.parse_args()
    filled = install(args.laravel, args.rows)
    print(f"bench_rows: {args.rows} rows ({'written' if filled else 'already present'}); "
          "GET /rows installed")


if __name__ == "__main__":
    main()
