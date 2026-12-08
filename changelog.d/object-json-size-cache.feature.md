Added `Value::estimated_json_encoded_size`. Objects cache their size, so re-estimating after a small change only walks the objects that changed.

authors: gwenaskell
