/* SPDX-License-Identifier: AGPL-3.0-or-later */
/*
 * Close a MuPDF device inside our own fz_try boundary.
 *
 * fz_close_device can throw: the draw device refuses to close with items left
 * on its stack when a page run was interrupted (for example by a render
 * cancellation cookie). The `mupdf` crate's Device::drop calls fz_close_device
 * unconditionally, and a throw with no handler makes MuPDF exit the process
 * (error.c: `aborting process from uncaught error!`).
 *
 * Closing here first lets the caller turn that error into a value. On both
 * success and failure fz_close_device runs fz_disable_device in its always
 * block, so the following Device::drop's close is a no-op; fz_drop_device can
 * then release the (possibly incomplete) device without throwing.
 */
#include "mupdf/fitz.h"
#include <stddef.h>
#include <stdio.h>

int kitab_close_device(fz_context *ctx, fz_device *dev, char *error, size_t capacity)
{
    int ok = 1;
    if (dev == NULL) {
        return 1;
    }
    fz_try(ctx) {
        fz_close_device(ctx, dev);
    }
    fz_catch(ctx) {
        ok = 0;
        if (error != NULL && capacity > 0) {
            snprintf(error, capacity, "%s", fz_caught_message(ctx));
        }
    }
    return ok;
}
