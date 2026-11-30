package app.ogdeveloper.jdbc;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.lang.reflect.Proxy;
import java.sql.Connection;
import java.sql.SQLException;
import java.sql.Statement;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;

class AbortedTransactionRecoveryTest {

    private interface TransactionStateConnection extends Connection {
        String getTransactionState();
    }

    @Test
    void throwableMessageReportsAbortedTransactionInsteadOfStaleCause() {
        SQLException stalePriorError = new SQLException(
            "[10.0.0.1:52758/10.0.10.92:15400] ERROR: invalid input syntax for integer: \"POC/TBD table structure mismatch: old\"",
            "22P02"
        );
        SQLException abortedError = new SQLException(
            "ERROR: current transaction is aborted, commands ignored until end of transaction block",
            "25P02",
            stalePriorError
        );

        String message = OgdeveloperJdbcPlugin.throwableMessage(abortedError);
        assertTrue(message.contains("current transaction is aborted"), "unexpected message: " + message);
        assertFalse(message.contains("POC/TBD table structure mismatch"), "stale cause leaked: " + message);
    }

    @Test
    void throwableMessageStillUnwrapsRegularRootCause() {
        SQLException rootCause = new SQLException("ERROR: division by zero", "22012");
        RuntimeException wrapper = new RuntimeException("outer wrapper", rootCause);

        assertEquals("ERROR: division by zero", OgdeveloperJdbcPlugin.throwableMessage(wrapper));
    }

    @Test
    void isAbortedTransactionErrorDetectsSqlStateAndMessage() {
        assertTrue(OgdeveloperJdbcPlugin.isAbortedTransactionError(
            new SQLException("aborted", "25P02")
        ));
        assertTrue(OgdeveloperJdbcPlugin.isAbortedTransactionError(
            new RuntimeException(new SQLException("ERROR: current transaction is aborted, commands ignored"))
        ));
        assertFalse(OgdeveloperJdbcPlugin.isAbortedTransactionError(
            new SQLException("ERROR: invalid input syntax for integer", "22P02")
        ));
    }

    @Test
    void recoverAbortedTransactionRunsRollbackSqlOnAutoCommitConnection() {
        AtomicReference<String> txState = new AtomicReference<>("FAILED");
        AtomicBoolean closed = new AtomicBoolean(false);
        AtomicBoolean jdbcRollbackCalled = new AtomicBoolean(false);
        List<String> executedSql = new ArrayList<>();

        Statement statement = (Statement) Proxy.newProxyInstance(
            Statement.class.getClassLoader(),
            new Class<?>[] { Statement.class },
            (proxy, method, args) -> switch (method.getName()) {
                case "execute" -> {
                    String sql = String.valueOf(args[0]);
                    executedSql.add(sql);
                    if ("ROLLBACK".equalsIgnoreCase(sql.trim())) {
                        txState.set("IDLE");
                    }
                    yield false;
                }
                case "close" -> null;
                default -> defaultReturnValue(method.getReturnType());
            }
        );

        Connection conn = (Connection) Proxy.newProxyInstance(
            TransactionStateConnection.class.getClassLoader(),
            new Class<?>[] { TransactionStateConnection.class },
            (proxy, method, args) -> switch (method.getName()) {
                case "getTransactionState" -> txState.get();
                case "isClosed" -> closed.get();
                case "getAutoCommit" -> true;
                case "rollback" -> {
                    jdbcRollbackCalled.set(true);
                    throw new SQLException("Cannot rollback when autoCommit is enabled.");
                }
                case "createStatement" -> statement;
                case "close" -> {
                    closed.set(true);
                    yield null;
                }
                default -> defaultReturnValue(method.getReturnType());
            }
        );

        assertTrue(OgdeveloperJdbcPlugin.isTransactionAborted(conn));
        assertTrue(OgdeveloperJdbcPlugin.recoverAbortedTransaction(conn, false));
        assertEquals(List.of("ROLLBACK"), executedSql);
        assertFalse(jdbcRollbackCalled.get(), "must use SQL ROLLBACK when autoCommit is true");
        assertFalse(OgdeveloperJdbcPlugin.isTransactionAborted(conn));
        assertFalse(closed.get());
    }

    @Test
    void recoverAbortedTransactionClosesConnectionWhenRollbackFails() {
        AtomicBoolean closed = new AtomicBoolean(false);

        Statement failingStatement = (Statement) Proxy.newProxyInstance(
            Statement.class.getClassLoader(),
            new Class<?>[] { Statement.class },
            (proxy, method, args) -> switch (method.getName()) {
                case "execute" -> throw new SQLException("broken pipe");
                case "close" -> null;
                default -> defaultReturnValue(method.getReturnType());
            }
        );

        Connection conn = (Connection) Proxy.newProxyInstance(
            TransactionStateConnection.class.getClassLoader(),
            new Class<?>[] { TransactionStateConnection.class },
            (proxy, method, args) -> switch (method.getName()) {
                case "getTransactionState" -> "FAILED";
                case "isClosed" -> closed.get();
                case "getAutoCommit" -> true;
                case "createStatement" -> failingStatement;
                case "close" -> {
                    closed.set(true);
                    yield null;
                }
                default -> defaultReturnValue(method.getReturnType());
            }
        );

        assertFalse(OgdeveloperJdbcPlugin.recoverAbortedTransaction(conn, false));
        assertTrue(closed.get(), "poisoned connection must be closed when ROLLBACK fails");
    }

    private static Object defaultReturnValue(Class<?> returnType) {
        if (returnType == boolean.class) return false;
        if (returnType == int.class) return 0;
        if (returnType == long.class) return 0L;
        return null;
    }
}
