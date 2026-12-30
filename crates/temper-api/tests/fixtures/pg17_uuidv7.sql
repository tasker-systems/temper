-- Production's Postgres 17 has the `pg_uuidv7` extension; the stock 17 image has neither it nor 18's
-- built-in `uuidv7()`. Run this in `template1` of a throwaway 17 server before migrating a test
-- database there: the canonical schema finds no extension and wraps this function instead.
CREATE OR REPLACE FUNCTION public.uuidv7() RETURNS uuid LANGUAGE sql VOLATILE AS $$
  SELECT encode(
           set_bit(set_bit(
             overlay(uuid_send(gen_random_uuid())
                     PLACING substring(int8send((extract(epoch FROM clock_timestamp()) * 1000)::bigint) FROM 3)
                     FROM 1 FOR 6),
             52, 1), 53, 1), 'hex')::uuid
$$;
