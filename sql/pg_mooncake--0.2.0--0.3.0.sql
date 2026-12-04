-- Remove the SQL entry point for the upstream-removed backend function.
DROP PROCEDURE IF EXISTS mooncake.load_files(text, text[]);
