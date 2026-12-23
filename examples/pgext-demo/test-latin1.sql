-- Text needs a UTF8 database: in LATIN1 the runtime refuses instead of
-- handing Rust bytes that aren't UTF-8.
CREATE EXTENSION pgext_demo;
DO $$
BEGIN
  ASSERT safe_div(9, 3) = 3, 'non-text functions still work';
  PERFORM hello('x');
  RAISE 'hello did not fail in LATIN1';
EXCEPTION WHEN feature_not_supported THEN NULL;
END $$;

-- SQL text, results and messages are converted, not stored as raw UTF-8. A
-- character LATIN1 lacks shows as '?' in a message.
DO $$
BEGIN
  ASSERT spi_accents(), 'SPI accents';
  ASSERT (SELECT msg = chr(233) FROM demo_log ORDER BY id DESC LIMIT 1), 'stored as LATIN1';
  BEGIN
    PERFORM raise_accents();
    RAISE 'raise_accents did not fail';
  EXCEPTION WHEN raise_exception THEN
    ASSERT SQLERRM = 'caf' || chr(233) || ' ?!', 'error text: ' || SQLERRM;
  END;
END $$;
