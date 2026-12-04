#include "postgres.h"

#include "access/htup_details.h"
#include "catalog/pg_type_d.h"
#include "fmgr.h"
#include "funcapi.h"
#include "miscadmin.h"
#include "portability/instr_time.h"
#include "utils/lsyscache.h"

PG_MODULE_MAGIC;
PG_FUNCTION_INFO_V1(distance_bench);

Datum
distance_bench(PG_FUNCTION_ARGS)
{
    Oid function = PG_GETARG_OID(0);
    int64 iterations = PG_GETARG_INT64(3);
    Oid *argument_types;
    int argument_count;
    FmgrInfo function_info;
    LOCAL_FCINFO(call, 2);
    instr_time elapsed;
    instr_time started;
    double checksum = 0;
    TupleDesc descriptor;
    Datum values[2];
    bool nulls[2] = {false, false};

    if (iterations <= 0)
        ereport(ERROR, (errmsg("iterations must be positive")));
    if (get_func_signature(function, &argument_types, &argument_count) != FLOAT8OID ||
        argument_count != 2 ||
        argument_types[0] != get_fn_expr_argtype(fcinfo->flinfo, 1) ||
        argument_types[1] != get_fn_expr_argtype(fcinfo->flinfo, 2))
        ereport(ERROR, (errmsg("expected a binary float8 function matching the input types")));
    pfree(argument_types);
    if (get_call_result_type(fcinfo, NULL, &descriptor) != TYPEFUNC_COMPOSITE)
        ereport(ERROR, (errmsg("expected a composite result")));
    BlessTupleDesc(descriptor);
    fmgr_info(function, &function_info);
    InitFunctionCallInfoData(*call, &function_info, 2, InvalidOid, NULL, NULL);
    call->args[0].value = PG_GETARG_DATUM(1);
    call->args[0].isnull = false;
    call->args[1].value = PG_GETARG_DATUM(2);
    call->args[1].isnull = false;

    INSTR_TIME_SET_CURRENT(started);
    for (int64 iteration = 0; iteration < iterations; iteration++)
    {
        Datum result;

        CHECK_FOR_INTERRUPTS();
        call->isnull = false;
        result = FunctionCallInvoke(call);
        if (call->isnull)
            ereport(ERROR, (errmsg("distance function returned NULL")));
        checksum += DatumGetFloat8(result);
    }
    INSTR_TIME_SET_CURRENT(elapsed);
    INSTR_TIME_SUBTRACT(elapsed, started);

    values[0] = Float8GetDatum(INSTR_TIME_GET_DOUBLE(elapsed) * 1e9 / iterations);
    values[1] = Float8GetDatum(checksum / iterations);
    PG_RETURN_DATUM(HeapTupleGetDatum(heap_form_tuple(descriptor, values, nulls)));
}
