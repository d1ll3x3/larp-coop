# RC7 · De la reproducción híbrida al tráfico con aspecto nativo

## Punto de partida

Objetivo visual para el invitado y el anfitrión: al girar la cámara, adelantar o subir a un coche, las ruedas siguen el firme, los ocupantes conservan su postura y el tráfico reacciona al contacto sin saltos ni daños inventados.

Dos pasadas del 20 de diciembre sobre una misma captura local, compilación experimental 3089c00, con diagnóstico activo. Una muestra por modo. Son la referencia previa al empaquetado. Falta repetir con dos personas en RC7.

| Medida | Trayectoria | Híbrido |
|---|---:|---:|
| Saltos totales, incluidos barcos | 11 | 11 |
| A menos de 50 m / 120 m (acumulados) | 1 / 3 | 0 / 2 |
| Salto máximo, m | 74,70 | 71,89 |
| Atascos del controlador físico | 213 | 212 |
| Pico de vehículos | 77 | 77 |
| Tiempo hasta el 95 % de vehículos, s | 6,61 | 6,09 |
| Tiempo hasta el 95 % de peatones, s | 25,94 | 25,91 |
| Transiciones registradas a física | 0 | 226 |

El observador sigue viendo hundimientos y T-pose. El contador de atascos omite la fase cinemática. Las 226 transiciones son ocasiones para medir discontinuidades. Por sí solas no demuestran oscilación.

RC7 activa KINEMATIC_HOLD, TRAJECTORY e HYBRID en la DLL. Para reproducir el control, pasar explícitamente `LARP_COOP_SYNC_HYBRID=0` al proceso del juego desde su arranque. Verificar en el registro que aparecen sync_night y sync_traj y falta el mensaje de activación de sync_hybrid. Para desactivar también la trayectoria y la retención, poner `LARP_COOP_SYNC_TRAJECTORY=0` y `LARP_COOP_SYNC_KINEMATIC_HOLD=0`. Reiniciar el juego tras cambiar opciones. No mezclar con GROUND, PASSENGERS o STALL_SMOOTH durante la comparación.

## Primera prueba entre amigos · 20 minutos

Todos en RC7, DLL actualizada, modo Full, partida respaldada. Anotar quién aloja y grabar ambas pantallas si es posible.

1. Cinco minutos en un cruce concurrido. Mirar un taxi con pasajeros, girarse y volver a mirarlo. Repetir al parar en un semáforo.
2. Cinco minutos siguiendo al mismo coche por una cuesta, un puente y su paso inferior. Comparar ambos lados al cambiar de altura.
3. Cinco minutos adelantando, frenando y cambiando conductor y pasajero con el coche detenido. Repetir con moto y comprobar por separado un barco parado.
4. Separarse, regresar y reconectar durante los últimos cinco minutos. Repetir intercambiando anfitrión e invitado.

Por incidencia anotar minuto, jugador, modelo, distancia aproximada y si ocurrió al aparecer, frenar, acercarse o cambiar de asiento. Exportar registros de ambos con Export Logs. Compartirlos en privado tras revisar claves, direcciones y rutas.

## Decisión técnica propuesta

Conservar la RC7 como referencia y probar primero cómo delegar suspensión y postura al motor. El [estudio de precedentes](TRAFICO_HIBRIDO.md) documenta por qué el reparto de autoridad de OneSync no basta para reproducir el movimiento en esta build. El [ensayo de continuidad](CONTINUIDAD.md) sirve para aislar cada cambio. Verificar cada llamada en 1.0.2.1 antes de usarla.

- **Física permanente** favorece la suspensión, pero el controlador ya perdió terreno en frenadas. Mantener como control.
- **Híbrido con física local cerca** es el candidato. Un único responsable de mover cada cuerpo por frame. El motor conserva las tareas de los ocupantes. Hay que demostrar continuidad al cambiar de controlador.
- **Posición forzada permanente** simplifica el seguimiento, con riesgo de ruedas inmóviles y cruces sin colisión. Descartarla para vehículos interactivos.

### 1. Localizar el primer frame incorrecto

En win/world.rs e hybrid.rs registrar por ID compartido y generación un historial corto de muestra recibida, antigüedad, pose objetivo y real, velocidad, modo, motivo del cambio, carga de colisión, contacto, asiento y tarea. Volcar solo alrededor de anomalías. Separar coches, motos y barcos, distancias, aparición y régimen estable. Medir también fotogramas congelados mientras el objetivo avanza. Sincronizar vídeo con el HUD de inicio, fin y repetición. Verificar que la instrumentación no altera el resultado.

### 2. Ruedas y suspensión

Comparar el mismo modelo local y remoto en llano, pendiente, bordillo, puente y salto. Distinguir error del origen del modelo, orientación incompleta, colisión sin cargar y pérdida de apoyo al liberar la física. Medir por eje cuando el motor lo permita y validar visualmente el giro. Si falla solo al liberar, probar conservar orientación y velocidad y esperar superficie válida en la planta correcta. Si falla durante la reproducción, revisar la pose transmitida antes de corregir altura. Evitar offsets Z universales, pegar vehículos en vuelo al suelo o ajustar dos veces en un frame.

### 3. T-pose y asientos

Clasificar peatón a pie, conductor y pasajero. Cruzar carga del modelo y animación, tarea primaria, asiento real, congelación y entrada tardía. Un asiento ocupado no demuestra postura correcta. Aislar el efecto de la orden de quedarse quieto. Probar una sola transición nativa al asiento libre y reintento limitado únicamente ante fallo confirmado. Respetar tareas de misión, combate, salida, caída y asientos ajenos. Comprobar cuatro ocupantes, cambios de conductor, ropa y reconexión.

### 4. Continuidad y contacto

Medir cambios de modo por vehículo y diferencia de posición, giro y velocidad antes y después. Probar histéresis solo si se confirma alternancia. Si falta información de red, medir edad y cadencia por entidad antes de ampliar radios. Priorizar trayectorias que se cruzan. Interrumpir una corrección bloqueada antes de atravesar otro cuerpo. Comprobar también daños, coches vacíos, policía y entradas del jugador. Los barcos requieren pruebas de flotación independientes.

### 5. Criterios propuestos para promover cada cambio

- Una variable por ensayo, cinco pares de pasadas alternando el orden sobre la misma traza. Comparar con RC7 y con tráfico local sin réplica. Contar fallos por minuto visible y por transición para detectar mejoras falsas por pérdida de población.
- Exigir cero T-pose visibles, hundimientos persistentes de más de 200 ms, saltos correctivos visibles a menos de 50 m, explosiones inducidas y robos de asiento en la batería. Revisar también los fallos más cortos en vídeo.
- Comparar percentil 95 del tiempo por frame, carga de población y cortes a 50–120 m. Rechazar si empeoran más del 5 % de forma repetida o si se ocultan entidades para mejorar cifras.
- Validar a 30, 60 y 120 FPS donde sea posible, con red local y con 80–150 ms de ida y vuelta, variación y 1 % de pérdida. Dos jugadores reales primero, después tres y cuatro si la configuración lo permite. Cerrar con una hora continua y reconexión.
- Ante un cierre, daño espurio o pérdida de control, desactivar el último cambio, conservar la reproducción y añadir una prueba de regresión. Solo promover tras comparar vídeo y métricas. Estos son objetivos pendientes.
