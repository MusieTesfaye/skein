<?php
ini_set('memory_limit', '-1');
$n = 20000000;
$composite = [];
for ($i = 0; $i <= $n; $i++) { $composite[] = false; }
$count = 0;
for ($i = 2; $i <= $n; $i++) {
    if (!$composite[$i]) {
        $count++;
        for ($j = $i * $i; $j <= $n; $j += $i) { $composite[$j] = true; }
    }
}
echo $count, "\n";
