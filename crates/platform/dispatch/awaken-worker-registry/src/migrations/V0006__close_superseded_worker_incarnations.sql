UPDATE {prefix}_worker
SET state = 'dead'
WHERE state NOT IN ('quiesced', 'dead')
  AND generation < (
      SELECT MAX(newer.generation)
      FROM {prefix}_worker AS newer
      WHERE newer.worker_id = {prefix}_worker.worker_id
  );
