-- The outbox holds references, not copies of historical paths. A local
-- deletion while offline therefore redacts even an unsent insert.
INSERT INTO sz_out(payload) SELECT json_object('op','history','uid',uid) FROM operation_history;
INSERT INTO sz_out(payload) SELECT json_object('op','memory','hash',sample_hash,'size',file_size)
    FROM archive_memory;
CREATE TRIGGER sz_history_new AFTER INSERT ON operation_history WHEN (SELECT NOT applying FROM sz_state)
BEGIN
    INSERT INTO sz_out(payload) VALUES(json_object('op','history','uid',NEW.uid));
END;
CREATE TRIGGER sz_history_remove AFTER DELETE ON operation_history WHEN (SELECT NOT applying FROM sz_state)
BEGIN
    INSERT INTO sz_out(payload) VALUES(json_object('op','history','uid',OLD.uid));
END;
CREATE TRIGGER sz_memory_new AFTER INSERT ON archive_memory WHEN (SELECT NOT applying FROM sz_state)
BEGIN
    INSERT INTO sz_out(payload) VALUES(json_object('op','memory','hash',NEW.sample_hash,'size',NEW.file_size));
END;
CREATE TRIGGER sz_memory_edit AFTER UPDATE ON archive_memory WHEN (SELECT NOT applying FROM sz_state)
BEGIN
    INSERT INTO sz_out(payload) VALUES(json_object('op','memory','hash',NEW.sample_hash,'size',NEW.file_size));
END;
CREATE TRIGGER sz_memory_remove AFTER DELETE ON archive_memory WHEN (SELECT NOT applying FROM sz_state)
BEGIN
    INSERT INTO sz_out(payload) VALUES(json_object('op','memory','hash',OLD.sample_hash,'size',OLD.file_size));
END;
