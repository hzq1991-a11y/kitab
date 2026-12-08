// Local exception boundary for MuPDF writer finalization; never edit Cargo's cache.
#include <mupdf/fitz.h>
#include <stdio.h>

static int close_writer(fz_context *ctx, fz_document_writer *writer, char *error, size_t capacity, int fail)
{
    int ok = 1;
    fz_var(ok);
    fz_try(ctx)
    {
        if (fail) fz_throw(ctx, FZ_ERROR_SYSTEM, "injected vector PDF close failure");
        fz_close_document_writer(ctx, writer);
    }
    fz_catch(ctx)
    {
        ok = 0;
        snprintf(error, capacity, "%s", fz_caught_message(ctx));
    }
    /* drop does not close/save the writer, and cannot throw. */
    fz_drop_document_writer(ctx, writer);
    return ok;
}

int kitab_close_writer(fz_context *ctx, fz_document_writer *writer, char *error, size_t capacity)
{
    return close_writer(ctx, writer, error, capacity, 0);
}

/* Called only by Rust unit tests; there is no product setting or environment hook. */
int kitab_test_close_writer_failure(fz_context *ctx, fz_document_writer *writer, char *error, size_t capacity)
{
    return close_writer(ctx, writer, error, capacity, 1);
}
