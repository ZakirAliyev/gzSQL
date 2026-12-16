// The data of the demo, and what there is to try with it.

const CITIES = ["Bakı", "Gəncə", "Sumqayıt", "Şəki", "Quba"];
const NAMES = ["Aysel", "Orxan", "Nigar", "Elvin", "Leyla", "Tural", "Günel", "Rəşad", "Səbinə", "Kənan"];
const ORDERS = 5000;

/** The same for everybody, so that the texts about it are true. */
export function sampleData() {
  let seed = 7;
  const random = (limit) => {
    seed = (seed * 48271) % 2147483647;
    return seed % limit;
  };
  const users = NAMES.map((name, i) => `('${name}', '${CITIES[i % CITIES.length]}')`);
  const orders = Array.from({ length: ORDERS }, () => {
    const total = `${5 + random(300)}.${10 + random(90)}`;
    return `(${1 + random(NAMES.length)}, ${total}, DATE_ADD('day', ${random(365)}, '2026-01-01'))`;
  });
  return `
    CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL, city TEXT);
    CREATE TABLE orders (
      id SERIAL PRIMARY KEY,
      user_id INT NOT NULL REFERENCES users ON DELETE CASCADE,
      total DECIMAL(10, 2) NOT NULL,
      day DATE NOT NULL
    );
    CREATE INDEX orders_user ON orders (user_id, day);
    INSERT INTO users (name, city) VALUES ${users.join(", ")};
    INSERT INTO orders (user_id, total, day) VALUES ${orders.join(", ")};
    KEEP HISTORY FOREVER;`;
}

const now = () => new Date().toISOString().replace("T", " ").replace("Z", "");

export const EXAMPLES = [
  {
    name: "Join and group",
    sql: () => `-- Who spent the most?
SELECT u.name, u.city, COUNT(*) AS orders, SUM(o.total) AS spent
FROM users u
JOIN orders o ON o.user_id = u.id
GROUP BY u.name, u.city
ORDER BY spent DESC
LIMIT 5;`,
  },
  {
    name: "Look back in time",
    sql: () => `-- A mistake: nobody wanted this.
DELETE FROM orders WHERE total > 100;
SELECT COUNT(*) AS left_over FROM orders;

-- The table as it was when you chose this example (in UTC):
SELECT COUNT(*) AS before FROM orders AS OF '${now()}';

-- Bring the lost rows back.
INSERT INTO orders
  SELECT * FROM orders AS OF '${now()}'
  WHERE id NOT IN (SELECT id FROM orders);`,
  },
  {
    name: "Window functions",
    sql: () => `-- The two largest orders of each city
SELECT * FROM (
  SELECT u.city, u.name, o.total,
    RANK() OVER (PARTITION BY u.city ORDER BY o.total DESC) AS place
  FROM orders o
  JOIN users u ON u.id = o.user_id
) ranked
WHERE place <= 2
ORDER BY city, place;`,
  },
  {
    name: "Plans and indexes",
    sql: () => `-- The index on (user_id, day) finds these rows in order.
EXPLAIN SELECT * FROM orders WHERE user_id = 3 ORDER BY day DESC LIMIT 10;

-- Nothing helps here, so the whole table is read.
EXPLAIN SELECT * FROM orders WHERE total > 300;

CREATE INDEX IF NOT EXISTS orders_total ON orders (total);
EXPLAIN SELECT * FROM orders WHERE total > 300;`,
  },
  {
    name: "Transactions",
    sql: () => `BEGIN;
UPDATE users SET city = 'Naxçıvan' WHERE id <= 3;
SELECT name, city FROM users WHERE id <= 4 ORDER BY id;
ROLLBACK;
SELECT name, city FROM users WHERE id <= 4 ORDER BY id;`,
  },
  {
    name: "JSON and dates",
    sql: () => `DROP TABLE IF EXISTS events;
CREATE TABLE events (at TIMESTAMP DEFAULT NOW(), data JSON);
INSERT INTO events (data) VALUES
  ('{"kind": "login", "user": {"id": 3}}'),
  ('{"kind": "order", "items": [5, 8]}');
SELECT DATE_TRUNC('hour', at) AS hour,
  data ->> 'kind' AS kind,
  data -> 'items' -> 0 AS first_item
FROM events;`,
  },
];
