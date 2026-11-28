A pure function whose body loops over calls and whose calls repeat (a table scan) stays a call, so repeated calls are answered from the memo of earlier results instead of running the loop again.
