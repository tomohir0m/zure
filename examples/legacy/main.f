C     Coupled map lattice (chaotic), FORTRAN 77 style with COMMON
      PROGRAM CML
      INCLUDE 'cml.inc'
      INTEGER IT, NSTEP
      PARAMETER (NSTEP=2000)
      CALL INIT
      DO 100 IT = 1, NSTEP
         CALL CALC_FLUX
         CALL UPDATE
         IF (MOD(IT,200) .EQ. 0) CALL OUTPUT(IT)
  100 CONTINUE
      END

      SUBROUTINE INIT
      INCLUDE 'cml.inc'
      INTEGER I
      R   = 3.875D0
      EPS = 0.3125D0
      DO 10 I = 1, NX
         U(I) = DBLE(MOD(I*37, 97)) * 0.0078125D0
   10 CONTINUE
      END
