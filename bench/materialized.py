"""The materialized views and the TimescaleDB continuous aggregates that
bench/taxi.py measures, and the asks written over them.

Each keeps one view of bench/trips.sql as PostgreSQL would: the same keys,
at the view's narrowest bucket. It keeps only counts and sums, which add
across buckets and groups, so an avg, a variance and a standard deviation
come from them in the ask. A median, percentile, mode or distinct count
does not merge from rows per bucket, so MATERIALIZED_ASKS has None for it.
"""

# The SELECT of each view, less its bucket and the table of the trips.
SELECTS = {
    "trips_hourly": """
SELECT {bucket} AS bucket, payment_type, pu_location_id, borough,
       count(*) AS trips, count(fare_amount) AS fares, sum(fare_amount) AS fare,
       sum(fare_amount * fare_amount) AS fare_squares
  FROM {trips} LEFT JOIN taxi_zones ON location_id = pu_location_id
 GROUP BY 1, 2, 3, 4""",
    "dropoffs_hourly": """
SELECT {bucket} AS bucket, do_location_id, borough,
       count(*) AS trips, sum(tip_amount) AS tips, count(trip_distance) AS distances,
       sum(trip_distance) AS distance, sum(fare_amount) AS fare
  FROM {trips} LEFT JOIN taxi_zones ON location_id = do_location_id
 GROUP BY 1, 2, 3""",
}
# The keys, for the unique index that a concurrent refresh needs. A trip of
# a zone missing from taxi_zones has a null borough, so the keys hold nulls.
INDEXES = {
    "trips_hourly": "(bucket, payment_type, pu_location_id, borough) NULLS NOT DISTINCT",
    "dropoffs_hourly": "(bucket, do_location_id, borough) NULLS NOT DISTINCT",
}


def materialized_statement(name: str) -> str:
    bucket = "date_bin('1 hour', pickup_at, timestamptz 'epoch')"
    select = SELECTS[name].format(bucket=bucket, trips="yellow_trips")
    return f"CREATE MATERIALIZED VIEW {name} AS {select}"


# The copy of yellow_trips that the continuous aggregates read. Straum
# refuses a hypertable, so it reads the plain table on the same server.
HYPERTABLE = "yellow_trips_hypertable"
# A hypertable's time column must not be null. Straum puts a trip with no
# pickup time in no bucket, so an ask with a range never counts it.
HYPERTABLE_STATEMENTS = [
    f"CREATE TABLE {HYPERTABLE} (LIKE yellow_trips)",
    f"ALTER TABLE {HYPERTABLE} ALTER pickup_at SET NOT NULL",
    f"SELECT create_hypertable('{HYPERTABLE}', by_range('pickup_at'))",
    f"INSERT INTO {HYPERTABLE} SELECT * FROM yellow_trips WHERE pickup_at IS NOT NULL",
]


def continuous_statement(name: str) -> str:
    bucket = "time_bucket('1 hour', pickup_at)"
    select = SELECTS[name].format(bucket=bucket, trips=HYPERTABLE)
    return f"CREATE MATERIALIZED VIEW {name} WITH (timescaledb.continuous) AS {select}"


# The changes that the continuous mode times a refresh after. A column set
# to itself changes no answer, but TimescaleDB marks the row's buckets for a
# refresh.
CHANGED_TRIPS = {
    "1,000 trips of one day": f"""UPDATE {HYPERTABLE} SET fare_amount = fare_amount
     WHERE (pickup_at, id) IN (
           SELECT pickup_at, id FROM {HYPERTABLE}
            WHERE pickup_at >= '2024-01-17T00:00:00-05:00'
              AND pickup_at < '2024-01-18T00:00:00-05:00'
            ORDER BY id LIMIT 1000)""",
    "1,000 trips over six months": f"""UPDATE {HYPERTABLE} SET fare_amount = fare_amount
     WHERE id IN (SELECT id FROM {HYPERTABLE} WHERE id % 20000 = 0 ORDER BY id LIMIT 1000)""",
}


ALL_TIME = "bucket >= '2000-01-01T00:00:00Z' AND bucket < '2030-01-01T00:00:00Z'"
ONE_DAY = (
    "bucket >= '2024-01-17T00:00:00-05:00' AND bucket < '2024-01-18T00:00:00-05:00'"
)
ONE_MONTH = "bucket >= '2024-01-01T00:00:00Z' AND bucket < '2024-02-01T00:00:00Z'"

# Each of bench/taxi.py's asks by name, as SQL over the materialized
# views with the ask's own range, or None where none answers it.
# Counts are summed back to bigint, as Straum answers them; an avg is a
# sum over a count of the values that are not null.
MATERIALIZED_ASKS: dict[str, str | None] = {
    "Trips": f"SELECT sum(trips)::bigint FROM trips_hourly WHERE {ALL_TIME}",
    "Card trips": f"""SELECT sum(trips)::bigint FROM trips_hourly
            WHERE payment_type = 1 AND {ALL_TIME}""",
    "Trips by pickup borough": f"""SELECT borough, sum(trips)::bigint FROM trips_hourly
            WHERE {ALL_TIME}
            GROUP BY borough""",
    "Fares by payment type": f"""SELECT payment_type, sum(trips)::bigint, sum(fare),
                  sum(fare) / NULLIF(sum(fares), 0)
             FROM trips_hourly
            WHERE {ALL_TIME}
            GROUP BY payment_type""",
    # The sample variance from the count, sum and sum of squares.
    "Fare spread by payment type": f"""SELECT payment_type, variance, sqrt(variance)
             FROM (SELECT payment_type,
                          (sum(fares) * sum(fare_squares) - sum(fare) * sum(fare))
                          / NULLIF(sum(fares) * (sum(fares) - 1), 0) AS variance
                     FROM trips_hourly
                    WHERE {ALL_TIME}
                    GROUP BY payment_type) AS spread""",
    "Median fare": None,
    "p99 fare by payment type": None,
    "Most common fare by payment type": None,
    "Distinct fares by payment type": None,
    "Median fare per hour, one day": None,
    "Manhattan pickups, one week": """SELECT sum(trips)::bigint FROM trips_hourly
            WHERE borough = 'Manhattan'
              AND bucket >= '2024-01-08T00:00:00-05:00'
              AND bucket < '2024-01-15T00:00:00-05:00'""",
    "Trips per hour, one day": f"""SELECT bucket, sum(trips)::bigint FROM trips_hourly
            WHERE {ONE_DAY}
            GROUP BY bucket""",
    "Trips per hour by borough, one month": f"""SELECT bucket, borough, sum(trips)::bigint
             FROM trips_hourly
            WHERE {ONE_MONTH}
            GROUP BY bucket, borough""",
    "Trips per day by borough, one month": f"""SELECT date_bin('1 day', bucket, timestamptz 'epoch'), borough,
                  sum(trips)::bigint
             FROM trips_hourly
            WHERE {ONE_MONTH}
            GROUP BY 1, 2""",
    # Straum's open range reads every bucket it holds; a trip with no
    # pickup time has none.
    "Fares per week": """SELECT date_bin('7 days', bucket, timestamptz 'epoch'),
                  sum(trips)::bigint, sum(fare)
             FROM trips_hourly
            WHERE bucket IS NOT NULL
            GROUP BY 1""",
    "Tips by dropoff borough": f"""SELECT borough, sum(trips)::bigint, sum(tips),
                  sum(distance) / NULLIF(sum(distances), 0), sum(fare)
             FROM dropoffs_hourly
            WHERE {ALL_TIME}
            GROUP BY borough""",
}
